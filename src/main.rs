mod automount;
mod camera;
mod config;
mod eject;
mod hash_cache;
mod immich;
mod ledger;
mod media;
mod sync;
mod transcode;

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cosmic::app::{Core, Settings, Task};
use cosmic::iced::futures::SinkExt;
use cosmic::iced::{Alignment, Length, Size, Subscription};
use cosmic::widget::segmented_button;
use cosmic::{executor, widget, Application, ApplicationExt, Element};
use immich::{AuthMode, Session};
use sync::{SyncProgress, SyncSummary};

static CAMERA_SCANNING_PAUSED: AtomicBool = AtomicBool::new(false);

// The real sync state lives in `SyncState` below.
#[derive(Clone, Debug)]
enum SyncState {
    Idle,
    Running {
        progress: SyncProgress,
        cancel: Arc<AtomicBool>,
        cancelling: bool,
    },
    Finished(SyncSummary),
}

#[derive(Clone, Debug, Default)]
enum EjectState {
    #[default]
    Idle,
    Ejecting,
    Done,
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum Message {
    AuthModeSelected(segmented_button::Entity),
    ServerUrlChanged(String),
    EmailChanged(String),
    PasswordChanged(String),
    ApiKeyChanged(String),
    TogglePasswordVisibility,
    ToggleApiKeyVisibility,
    OpenApiKeySettings,
    SignIn,
    SignInSucceeded(Session),
    SignInFailed(String),
    CredentialsLoaded(Option<config::SavedCredentials>),
    CredentialsSaved(Result<(), String>),
    CredentialsDeleted(Result<(), String>),
    SignOut,
    CameraChanged(Option<camera::CameraInfo>),
    RefreshCamera,
    ToggleUpdateDates(bool),
    ToggleWipeWhenFull(bool),
    ToggleAutoEject(bool),
    ToggleReencodeVideos(bool),
    StartSync,
    SyncProgress(SyncProgress),
    CancelSync,
    SyncFinished(SyncSummary),
    EjectDevice,
    EjectFinished(Result<(), String>),
}

pub struct App {
    core: Core,
    auth_mode: AuthMode,
    auth_model: segmented_button::SingleSelectModel,
    server_url: String,
    email: String,
    password: String,
    api_key: String,
    password_hidden: bool,
    api_key_hidden: bool,
    signing_in: bool,
    sign_in_error: Option<String>,
    credential_note: Option<String>,
    form_edited: bool,
    session: Option<Session>,
    camera: Option<camera::CameraInfo>,
    update_dates: bool,
    wipe_when_full: bool,
    auto_eject: bool,
    reencode_videos: bool,
    sync_state: SyncState,
    eject_state: EjectState,
    eject_device_key: Option<String>,
}

fn auth_model() -> segmented_button::SingleSelectModel {
    segmented_button::Model::builder()
        .insert(|b| {
            b.text("API key")
                .icon(widget::icon::from_name("dialog-password-symbolic"))
                .data(AuthMode::ApiKey)
                .activate()
        })
        .insert(|b| {
            b.text("Email & password")
                .icon(widget::icon::from_name("user-info-symbolic"))
                .data(AuthMode::Password)
        })
        .build()
}

fn auth_mode_position(mode: AuthMode) -> u16 {
    match mode {
        AuthMode::ApiKey => 0,
        AuthMode::Password => 1,
    }
}

fn icon_badge<'a>(name: &'static str, size: u16) -> Element<'a, Message> {
    widget::container(widget::icon::from_name(name).size(size))
        .class(cosmic::theme::Container::custom(|theme| {
            let cosmic = theme.cosmic();
            let accent: cosmic::iced::Color = cosmic.accent_color().into();
            cosmic::iced::widget::container::Style {
                icon_color: Some(accent),
                text_color: Some(accent),
                background: Some(cosmic::iced::Background::Color(cosmic::iced::Color {
                    a: 0.14,
                    ..accent
                })),
                border: cosmic::iced::Border {
                    radius: cosmic.radius_m().into(),
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .padding(10)
        .into()
}

fn leading_icon<'a>(name: &'static str) -> Element<'a, Message> {
    widget::container(widget::icon::from_name(name).size(16))
        .padding(8)
        .into()
}

fn action_button<'a>(
    label: impl Into<String>,
    icon_name: Option<&'static str>,
    class: cosmic::theme::Button,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let label = label.into();
    let mut content = widget::Row::new()
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Length::Fill)
        .push(widget::space::horizontal());
    if let Some(icon_name) = icon_name {
        content = content.push(widget::icon::from_name(icon_name).size(16));
    }
    content = content
        .push(widget::text::body(label))
        .push(widget::space::horizontal());
    widget::button::custom(content)
        .class(class)
        .padding([8, 14])
        .width(Length::Fill)
        .on_press_maybe(on_press)
        .into()
}

fn field<'a>(label: &'a str, input: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::Column::new()
        .spacing(4)
        .width(Length::Fill)
        .push(widget::text::caption_heading(label))
        .push(input)
        .into()
}

fn open_in_browser(url: &str) -> Result<(), String> {
    let mut command = if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Could not open the browser: {error}"))
}

impl App {
    fn save_config(&self) {
        config::save(&config::Config {
            server_url: self.server_url.clone(),
            update_dates: self.update_dates,
            wipe_when_full: self.wipe_when_full,
            auto_eject: self.auto_eject,
            reencode_videos: self.reencode_videos,
        });
    }

    fn update_title(&mut self) -> Task<Message> {
        let title = "Mini Cam → Immich";
        self.set_header_title(title.to_string());
        if let Some(id) = self.core.main_window_id() {
            self.set_window_title(title.to_string(), id)
        } else {
            Task::none()
        }
    }

    fn sign_in_view(&self) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();

        let mut form = widget::Column::new()
            .spacing(12)
            .width(Length::Fill)
            .push(field(
                "Immich server URL",
                widget::text_input("https://immich.example.com", &self.server_url)
                    .leading_icon(leading_icon("network-server-symbolic"))
                    .on_input(Message::ServerUrlChanged)
                    .on_submit(|_| Message::SignIn)
                    .width(Length::Fill),
            ))
            .push(
                widget::segmented_control::horizontal(&self.auth_model)
                    .on_activate(Message::AuthModeSelected),
            );

        match self.auth_mode {
            AuthMode::Password => {
                form = form
                    .push(field(
                        "Email address",
                        widget::text_input("you@example.com", &self.email)
                            .leading_icon(leading_icon("user-info-symbolic"))
                            .on_input(Message::EmailChanged)
                            .on_submit(|_| Message::SignIn)
                            .width(Length::Fill),
                    ))
                    .push(field(
                        "Password",
                        widget::secure_input(
                            "Password",
                            &self.password,
                            Some(Message::TogglePasswordVisibility),
                            self.password_hidden,
                        )
                        .on_input(Message::PasswordChanged)
                        .on_submit(|_| Message::SignIn)
                        .width(Length::Fill),
                    ));
            }
            AuthMode::ApiKey => {
                form = form
                    .push(field(
                        "API key",
                        widget::secure_input(
                            "Immich API key",
                            &self.api_key,
                            Some(Message::ToggleApiKeyVisibility),
                            self.api_key_hidden,
                        )
                        .on_input(Message::ApiKeyChanged)
                        .on_submit(|_| Message::SignIn)
                        .width(Length::Fill),
                    ))
                    .push(
                        widget::Row::new()
                            .spacing(spacing.space_xs)
                            .align_y(Alignment::Center)
                            .push(
                                widget::button::link("Create an API key in Immich")
                                    .trailing_icon(true)
                                    .on_press(Message::OpenApiKeySettings),
                            )
                            .push(widget::text::caption("Saved for next launch")),
                    )
                    .push(widget::text::caption(
                        "Immich recommends API keys for third-party apps. The key gets full account access unless scoped.",
                    ));
            }
        }

        if let Some(error) = &self.sign_in_error {
            let warning: Element<'_, Message> = widget::warning(error.as_str()).into();
            form = form.push(warning);
        }

        let can_submit = self.can_submit_sign_in();

        if self.signing_in {
            form = form.push(
                widget::Row::new()
                    .spacing(spacing.space_xs)
                    .align_y(Alignment::Center)
                    .push(widget::progress_bar::indeterminate_circular())
                    .push(widget::text::body("Signing in…")),
            );
        }

        form = form.push(action_button(
            if self.signing_in {
                "Signing in…"
            } else {
                "Sign in"
            },
            None,
            cosmic::theme::Button::Suggested,
            can_submit.then_some(Message::SignIn),
        ));

        let card = widget::container(form)
            .class(cosmic::theme::Container::Card)
            .padding(20)
            .width(Length::Fill);

        let header = widget::Column::new()
            .spacing(6)
            .align_x(Alignment::Center)
            .width(Length::Fill)
            .push(icon_badge("camera-photo-symbolic", 24))
            .push(widget::text::title3("Mini Cam → Immich"))
            .push(
                widget::text::body("Back up photos and videos from your mini camera to Immich.")
                    .align_x(Alignment::Center),
            );

        widget::Column::new()
            .spacing(spacing.space_s)
            .width(Length::Fill)
            .max_width(560.0)
            .align_x(Alignment::Center)
            .push(header)
            .push(card)
            .push(
                widget::text::caption(
                    "Server URL saved locally · credentials saved for next launch",
                )
                .align_x(Alignment::Center),
            )
            .into()
    }

    fn signed_in_view(&self) -> Element<'_, Message> {
        let Some(session) = self.session.as_ref() else {
            return self.sign_in_view();
        };
        let spacing = cosmic::theme::spacing();
        let running = matches!(self.sync_state, SyncState::Running { .. });

        let mut column = widget::Column::new()
            .spacing(spacing.space_s)
            .width(Length::Fill)
            .max_width(620.0)
            .align_x(Alignment::Center);

        // Top bar with app identity, signed-in status, and sign out.
        let top_bar = widget::Row::new()
            .spacing(spacing.space_s)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .push(icon_badge("camera-photo-symbolic", 16))
            .push(
                widget::Column::new()
                    .spacing(1)
                    .width(Length::Fill)
                    .push(widget::text::title4("Mini Cam → Immich"))
                    .push(widget::text::caption(format!(
                        "Signed in · {} · {}",
                        session.email, session.server_url
                    ))),
            )
            .push(
                widget::button::text("Sign out")
                    .leading_icon(widget::icon::from_name("application-exit-symbolic"))
                    .on_press_maybe((!running).then_some(Message::SignOut)),
            );
        column = column.push(top_bar);

        if let Some(note) = &self.credential_note {
            let warning: Element<'_, Message> = widget::warning(note.as_str()).into();
            column = column.push(warning);
        }

        // Last sync result card.
        if let SyncState::Finished(summary) = &self.sync_state {
            column = column.push(self.summary_card(summary));
        }

        // Mini camera card.
        column = column.push(self.camera_card());

        column.into()
    }

    fn storage_section(&self, storage: Option<camera::StorageUsage>) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();
        let Some(storage) = storage else {
            return widget::text::caption("Storage information unavailable").into();
        };

        let over_half = storage.is_more_than_half_full();
        let percent = storage.used_percent();
        let theme = cosmic::theme::active();
        let cosmic = theme.cosmic();
        let accent: cosmic::iced::Color = cosmic.accent_color().into();
        let warning: cosmic::iced::Color = cosmic.warning_color().into();
        let bar_color = if over_half { warning } else { accent };

        let percent_label = widget::text::caption_heading(format!("{percent}% full"));
        let percent_label: Element<'_, Message> = if over_half {
            percent_label
                .class(cosmic::theme::Text::Color(warning))
                .into()
        } else {
            percent_label.into()
        };

        let status_line = match (over_half, self.wipe_when_full) {
            (true, true) => "Over half full — uploaded files are removed from the camera",
            (true, false) => "Over half full — automatic cleanup is off",
            (false, _) => "Half full or less — files stay on the camera",
        };

        widget::Column::new()
            .spacing(spacing.space_xxs)
            .width(Length::Fill)
            .push(
                widget::Row::new()
                    .spacing(spacing.space_xs)
                    .align_y(Alignment::Center)
                    .push(widget::text::caption_heading("Device storage"))
                    .push(widget::space::horizontal())
                    .push(percent_label),
            )
            .push(
                widget::progress_bar::determinate_linear(storage.used_fraction())
                    .girth(Length::Fixed(8.0))
                    .bar_color(bar_color)
                    .width(Length::Fill),
            )
            .push(
                widget::Row::new()
                    .width(Length::Fill)
                    .push(widget::text::caption(format!(
                        "{} used of {} · {} free",
                        camera::format_bytes(storage.used_bytes),
                        camera::format_bytes(storage.total_bytes),
                        camera::format_bytes(storage.available_bytes)
                    )))
                    .push(widget::space::horizontal())
                    .push(widget::text::caption(status_line)),
            )
            .into()
    }

    fn camera_card(&self) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();
        let running = matches!(self.sync_state, SyncState::Running { .. });

        let ejected = matches!(self.eject_state, EjectState::Done);
        let (title, subtitle) = if let Some(camera) = &self.camera {
            (
                "Mini camera connected".to_string(),
                camera.root.display().to_string(),
            )
        } else if ejected {
            (
                "Mini camera ejected".to_string(),
                "You can safely remove it.".to_string(),
            )
        } else {
            (
                "Mini camera not detected".to_string(),
                "Connect your mini camera to sync its photos and videos.".to_string(),
            )
        };

        let header = widget::Row::new()
            .spacing(spacing.space_s)
            .align_y(Alignment::Center)
            .push(icon_badge("drive-removable-media-symbolic", 22))
            .push(
                widget::Column::new()
                    .spacing(2)
                    .width(Length::Fill)
                    .push(widget::text::heading(title))
                    .push(widget::text::caption(subtitle)),
            );

        let mut content = widget::Column::new()
            .spacing(spacing.space_s)
            .width(Length::Fill)
            .push(header);

        match &self.camera {
            Some(camera) => {
                let live_storage = match &self.sync_state {
                    SyncState::Running { progress, .. } => progress.storage.or(camera.storage),
                    _ => camera.storage,
                };
                content = content
                    .push(widget::divider::horizontal::default())
                    .push(self.storage_section(live_storage))
                    .push(widget::text::body(camera.summary()));

                if !running {
                    content = content
                        .push(widget::divider::horizontal::default())
                        .push(
                            widget::checkbox(self.update_dates)
                                .label("Update dates from recording time before upload")
                                .on_toggle(Message::ToggleUpdateDates)
                                .width(Length::Fill),
                        )
                        .push(
                            widget::text::caption(
                                "Photo EXIF and AVI dates are updated on a temp copy; originals stay untouched.",
                            ),
                        )
                        .push(
                            widget::checkbox(self.wipe_when_full)
                                .label("Delete files from camera after upload if over 50% full")
                                .on_toggle(Message::ToggleWipeWhenFull)
                                .width(Length::Fill),
                        )
                        .push(
                            widget::text::caption(
                                "Only files confirmed in Immich are deleted; cleanup stops at 50% full.",
                            ),
                        )
                        .push(
                            widget::checkbox(self.auto_eject)
                                .label("Eject camera automatically after syncing")
                                .on_toggle(Message::ToggleAutoEject)
                                .width(Length::Fill),
                        )
                        .push(widget::text::caption(
                            "Auto-eject only runs when syncing finishes without errors.",
                        ))
                        .push(
                            widget::checkbox(self.reencode_videos)
                                .label("Re-encode AVI videos to H.265 MP4")
                                .on_toggle(Message::ToggleReencodeVideos)
                                .width(Length::Fill),
                        )
                        .push(widget::text::caption(
                            "QuickSync when available, otherwise libx265. Already-uploaded videos are skipped before re-encoding.",
                        ));

                    let has_files = !camera.files.is_empty();
                    content = content.push(action_button(
                        if has_files {
                            format!("Sync {} files", camera.files.len())
                        } else {
                            "No media files found".to_string()
                        },
                        Some("emblem-synchronizing-symbolic"),
                        cosmic::theme::Button::Suggested,
                        (has_files && !running).then_some(Message::StartSync),
                    ));
                }
            }
            None => {
                if !ejected {
                    content = content.push(
                        widget::text::caption(
                            "Detection looks in /run/media and /media for a drive with PHOTO or VIDEO folders.",
                        ),
                    );
                    content = content.push(action_button(
                        "Check again",
                        Some("view-refresh-symbolic"),
                        cosmic::theme::Button::Standard,
                        Some(Message::RefreshCamera),
                    ));
                }
            }
        }

        if let SyncState::Running {
            progress,
            cancelling,
            ..
        } = &self.sync_state
        {
            content = content.push(widget::divider::horizontal::default());
            content = content.push(self.progress_view(progress, *cancelling));
        }

        widget::container(content)
            .class(cosmic::theme::Container::Card)
            .padding(spacing.space_m)
            .width(Length::Fill)
            .into()
    }

    fn progress_view(&self, progress: &SyncProgress, cancelling: bool) -> Element<'_, Message> {
        let spacing = cosmic::theme::spacing();

        let current = if progress.total == 0 {
            "Scanning camera…".to_string()
        } else if progress.current.is_empty() {
            format!("Found {} files", progress.total)
        } else {
            format!(
                "File {} of {} · {}",
                progress.current_index.min(progress.total),
                progress.total,
                progress.current
            )
        };

        let mut file_column = widget::Column::new()
            .spacing(2)
            .width(Length::Fill)
            .push(widget::text::heading(progress.phase.label()))
            .push(widget::text::caption(current));
        if matches!(progress.phase, sync::Phase::Hashing) && progress.bytes_total > 0 {
            let done = progress.bytes_done.min(progress.bytes_total);
            let percent = ((done as f64 / progress.bytes_total as f64) * 100.0).round() as u8;
            file_column = file_column.push(widget::text::caption(format!(
                "{} of {} read ({}%)",
                camera::format_bytes(done),
                camera::format_bytes(progress.bytes_total),
                percent
            )));
        }

        let mut row = widget::Row::new()
            .spacing(spacing.space_xs)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .push(file_column);
        if progress.total > 0 {
            row = row.push(
                widget::button::standard(if cancelling {
                    "Cancelling…"
                } else {
                    "Cancel"
                })
                .leading_icon(widget::icon::from_name("process-stop-symbolic"))
                .on_press_maybe((!cancelling).then_some(Message::CancelSync)),
            );
        }

        let mut counts = format!(
            "Uploaded {} · Skipped {} · Failed {}",
            progress.uploaded, progress.skipped, progress.failed
        );
        if progress.reencoded > 0 {
            counts.push_str(&format!(" · Re-encoded {}", progress.reencoded));
        }
        if progress.removed > 0 {
            counts.push_str(&format!(
                " · Removed {} ({})",
                progress.removed,
                camera::format_bytes(progress.freed_bytes)
            ));
        }

        let mut view = widget::Column::new()
            .spacing(spacing.space_xxs)
            .width(Length::Fill)
            .push(row)
            .push(
                widget::progress_bar::determinate_linear(if progress.total == 0 {
                    progress.phase.progress()
                } else {
                    progress.fraction()
                })
                .girth(Length::Fixed(8.0))
                .width(Length::Fill),
            )
            .push(widget::text::caption(counts));
        if progress.dated > 0 {
            view = view.push(widget::text::caption(format!(
                "Dates updated on {} upload{}",
                progress.dated,
                if progress.dated == 1 { "" } else { "s" }
            )));
        }
        view.into()
    }

    fn summary_card<'a>(&'a self, summary: &'a SyncSummary) -> Element<'a, Message> {
        let spacing = cosmic::theme::spacing();
        let title = if summary.fatal.is_some() {
            "Sync stopped"
        } else if summary.cancelled {
            "Sync cancelled"
        } else if summary.total == 0 {
            "Nothing to sync"
        } else {
            "Sync complete"
        };
        let error_icon = summary.fatal.is_some() || summary.failed > 0 || summary.remove_errors > 0;
        let icon_name = if error_icon {
            "dialog-warning-symbolic"
        } else {
            "emblem-ok-symbolic"
        };

        let mut content = widget::Column::new()
            .spacing(spacing.space_xxs)
            .width(Length::Fill)
            .push(
                widget::Row::new()
                    .spacing(spacing.space_xs)
                    .align_y(Alignment::Center)
                    .push(icon_badge(icon_name, 18))
                    .push(widget::text::heading(title)),
            );

        if let Some(fatal) = &summary.fatal {
            let warning: Element<'_, Message> = widget::warning(fatal.as_str()).into();
            content = content.push(warning);
        }

        if summary.total == 0 && summary.fatal.is_none() {
            content = content.push(widget::text::body(
                "No photo, video, or audio files were found on the mini camera.",
            ));
        } else {
            content = content.push(widget::text::body(format!(
                "Uploaded {} of {} · Skipped {} duplicate{} · Failed {}",
                summary.uploaded,
                summary.total,
                summary.skipped,
                if summary.skipped == 1 { "" } else { "s" },
                summary.failed
            )));
            if summary.removed > 0 {
                content = content.push(widget::text::caption(format!(
                    "Removed {} file{} from the camera ({})",
                    summary.removed,
                    if summary.removed == 1 { "" } else { "s" },
                    camera::format_bytes(summary.freed_bytes)
                )));
            }
            if summary.dated > 0 {
                content = content.push(widget::text::caption(format!(
                    "Recording dates were updated on {} upload{}",
                    summary.dated,
                    if summary.dated == 1 { "" } else { "s" }
                )));
            }
            if summary.reencoded > 0 {
                content = content.push(widget::text::caption(format!(
                    "Re-encoded {} video{} to H.265 MP4",
                    summary.reencoded,
                    if summary.reencoded == 1 { "" } else { "s" }
                )));
            }
            if summary.cancelled {
                content = content.push(widget::text::caption(format!(
                    "Stopped after {} of {} files.",
                    summary.processed(),
                    summary.total
                )));
            }
        }

        for error in summary.errors.iter().take(6) {
            content = content.push(widget::text::caption(error));
        }
        if summary.errors.len() > 6 {
            content = content.push(widget::text::caption(format!(
                "…and {} more error{}",
                summary.errors.len() - 6,
                if summary.errors.len() == 7 { "" } else { "s" }
            )));
        }

        if self.camera.is_some() {
            let ejecting = matches!(self.eject_state, EjectState::Ejecting);
            content = content.push(action_button(
                if ejecting {
                    "Ejecting…"
                } else {
                    "Eject camera"
                },
                Some("media-eject-symbolic"),
                cosmic::theme::Button::Standard,
                (!ejecting).then_some(Message::EjectDevice),
            ));
        }

        match &self.eject_state {
            EjectState::Done => {
                content = content.push(widget::text::caption("Camera ejected safely."));
            }
            EjectState::Failed(error) => {
                let warning: Element<'_, Message> = widget::warning(error.as_str()).into();
                content = content.push(warning);
            }
            EjectState::Idle | EjectState::Ejecting => {}
        }

        widget::container(content)
            .class(cosmic::theme::Container::Card)
            .padding(spacing.space_m)
            .width(Length::Fill)
            .into()
    }

    fn open_api_key_settings(&mut self) -> Task<Message> {
        let server = match immich::normalize_server_url(&self.server_url) {
            Ok(server) => server,
            Err(error) => {
                self.sign_in_error = Some(error);
                return Task::none();
            }
        };
        let url = format!("{server}/user-settings?isOpen=api-keys");
        if let Err(error) = open_in_browser(&url) {
            self.sign_in_error = Some(error);
        }
        Task::none()
    }

    fn can_submit_sign_in(&self) -> bool {
        !self.signing_in
            && !self.server_url.trim().is_empty()
            && match self.auth_mode {
                AuthMode::Password => !self.email.trim().is_empty() && !self.password.is_empty(),
                AuthMode::ApiKey => !self.api_key.trim().is_empty(),
            }
    }

    fn submit_sign_in(&mut self) -> Task<Message> {
        if self.signing_in {
            return Task::none();
        }
        let mode = self.auth_mode;
        let server = self.server_url.clone();
        let email = self.email.trim().to_string();
        let password = self.password.clone();
        let api_key = self.api_key.trim().to_string();

        if server.trim().is_empty() {
            self.sign_in_error = Some("Enter your Immich server URL.".into());
            return Task::none();
        }
        if mode == AuthMode::Password && email.is_empty() {
            self.sign_in_error = Some("Enter your Immich email address.".into());
            return Task::none();
        }
        if mode == AuthMode::Password && password.is_empty() {
            self.sign_in_error = Some("Enter your Immich password.".into());
            return Task::none();
        }
        if mode == AuthMode::ApiKey && api_key.is_empty() {
            self.sign_in_error = Some("Enter an Immich API key.".into());
            return Task::none();
        }

        self.signing_in = true;
        self.sign_in_error = None;

        cosmic::task::future(async move {
            let result = match mode {
                AuthMode::Password => {
                    immich::sign_in_with_password(&server, &email, &password).await
                }
                AuthMode::ApiKey => immich::sign_in_with_api_key(&server, &api_key).await,
            };
            match result {
                Ok(session) => Message::SignInSucceeded(session),
                Err(error) => Message::SignInFailed(error.message),
            }
        })
    }

    fn start_sync(&mut self) -> Task<Message> {
        if matches!(self.sync_state, SyncState::Running { .. }) {
            return Task::none();
        }
        let Some(session) = self.session.clone() else {
            return Task::none();
        };
        let Some(camera) = self.camera.clone() else {
            return Task::none();
        };
        if camera.files.is_empty() {
            return Task::none();
        }

        self.eject_state = EjectState::Idle;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = SyncProgress::new(camera.files.len());
        self.sync_state = SyncState::Running {
            progress: progress.clone(),
            cancel: cancel.clone(),
            cancelling: false,
        };
        sync_task(
            session,
            camera.root.clone(),
            self.update_dates,
            self.wipe_when_full,
            self.reencode_videos,
            cancel,
        )
    }

    fn eject_device(&mut self) -> Task<Message> {
        if matches!(self.sync_state, SyncState::Running { .. })
            || matches!(self.eject_state, EjectState::Ejecting)
        {
            return Task::none();
        }
        let Some(camera) = self.camera.as_ref() else {
            return Task::none();
        };
        let root = camera.root.clone();
        let key = eject::device_name_for_root(&root);
        if let Some(key) = key.as_ref() {
            automount::suppress_device(key);
        }
        self.eject_device_key = key;
        self.eject_state = EjectState::Ejecting;
        CAMERA_SCANNING_PAUSED.store(true, Ordering::Relaxed);
        eject_task(root)
    }
}

trait PhaseProgress {
    fn progress(self) -> f32;
}

impl PhaseProgress for sync::Phase {
    fn progress(self) -> f32 {
        match self {
            sync::Phase::Scanning => 0.0,
            sync::Phase::Preparing => 0.05,
            sync::Phase::Hashing => 0.1,
            sync::Phase::Checking => 0.25,
            sync::Phase::Reencoding => 0.4,
            sync::Phase::Uploading => 0.5,
        }
    }
}

fn camera_stream() -> impl futures::Stream<Item = Message> {
    cosmic::iced::stream::channel::<Message>(4, async |mut output| {
        let mut last: Option<Option<camera::CameraInfo>> = None;
        loop {
            if CAMERA_SCANNING_PAUSED.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            let snapshot = tokio::task::spawn_blocking(camera::scan_connected)
                .await
                .unwrap_or(None);
            if last.as_ref() != Some(&snapshot) {
                last = Some(snapshot.clone());
                if output.send(Message::CameraChanged(snapshot)).await.is_err() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
}

fn sync_task(
    session: Session,
    camera_root: std::path::PathBuf,
    update_dates: bool,
    wipe_when_full: bool,
    reencode_videos: bool,
    cancel: Arc<AtomicBool>,
) -> Task<Message> {
    let stream = cosmic::iced::stream::channel::<Message>(64, async move |mut output| {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SyncProgress>();
        let worker = tokio::spawn(sync::run(
            session,
            camera_root,
            update_dates,
            wipe_when_full,
            reencode_videos,
            cancel,
            tx,
        ));

        while let Some(progress) = rx.recv().await {
            if output.send(Message::SyncProgress(progress)).await.is_err() {
                worker.abort();
                return;
            }
        }

        let summary = match worker.await {
            Ok(summary) => summary,
            Err(error) => SyncSummary {
                fatal: Some(format!("Sync task failed: {error}")),
                ..Default::default()
            },
        };
        let _ = output.send(Message::SyncFinished(summary)).await;
    });

    cosmic::iced::Task::run(stream, cosmic::Action::App)
}

fn load_credentials_task() -> Task<Message> {
    cosmic::task::future(async {
        let credentials = tokio::task::spawn_blocking(config::load_credentials)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "credential load task failed");
                None
            });
        Message::CredentialsLoaded(credentials)
    })
}

fn save_credentials_task(credentials: config::SavedCredentials) -> Task<Message> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || config::save_credentials(&credentials))
            .await
            .unwrap_or_else(|error| Err(format!("Could not save credentials: {error}")));
        Message::CredentialsSaved(result)
    })
}

fn delete_credentials_task() -> Task<Message> {
    cosmic::task::future(async {
        let result = tokio::task::spawn_blocking(config::delete_credentials)
            .await
            .unwrap_or_else(|error| Err(format!("Could not delete credentials: {error}")));
        Message::CredentialsDeleted(result)
    })
}

fn eject_task(root: std::path::PathBuf) -> Task<Message> {
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || eject::eject_camera(&root))
            .await
            .unwrap_or_else(|error| Err(format!("Could not eject the camera: {error}")));
        Message::EjectFinished(result)
    })
}

impl Application for App {
    type Executor = executor::Default;
    type Flags = ();
    type Message = Message;

    const APP_ID: &'static str = "tech.jptr.MiniCamImmich";

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, _flags: Self::Flags) -> (Self, Task<Self::Message>) {
        let saved = config::load();
        let mut app = App {
            core,
            auth_mode: AuthMode::ApiKey,
            auth_model: auth_model(),
            server_url: saved.server_url,
            email: String::new(),
            password: String::new(),
            api_key: String::new(),
            password_hidden: true,
            api_key_hidden: true,
            signing_in: false,
            sign_in_error: None,
            credential_note: None,
            form_edited: false,
            session: None,
            camera: camera::scan_connected(),
            update_dates: saved.update_dates,
            wipe_when_full: saved.wipe_when_full,
            auto_eject: saved.auto_eject,
            reencode_videos: saved.reencode_videos,
            sync_state: SyncState::Idle,
            eject_state: EjectState::Idle,
            eject_device_key: None,
        };
        let title = app.update_title();
        (app, Task::batch(vec![title, load_credentials_task()]))
    }

    fn subscription(&self) -> Subscription<Self::Message> {
        Subscription::run(camera_stream)
    }

    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        match message {
            Message::AuthModeSelected(id) => {
                if !self.signing_in {
                    self.auth_model.activate(id);
                    if let Some(mode) = self.auth_model.data::<AuthMode>(id).copied() {
                        self.auth_mode = mode;
                        self.sign_in_error = None;
                        self.form_edited = true;
                    }
                }
            }
            Message::ServerUrlChanged(value) => {
                if !self.signing_in {
                    self.server_url = value;
                    self.sign_in_error = None;
                    self.form_edited = true;
                }
            }
            Message::EmailChanged(value) => {
                if !self.signing_in {
                    self.email = value;
                    self.sign_in_error = None;
                    self.form_edited = true;
                }
            }
            Message::PasswordChanged(value) => {
                if !self.signing_in {
                    self.password = value;
                    self.sign_in_error = None;
                    self.form_edited = true;
                }
            }
            Message::ApiKeyChanged(value) => {
                if !self.signing_in {
                    self.api_key = value;
                    self.sign_in_error = None;
                    self.form_edited = true;
                }
            }
            Message::TogglePasswordVisibility => self.password_hidden = !self.password_hidden,
            Message::ToggleApiKeyVisibility => self.api_key_hidden = !self.api_key_hidden,
            Message::OpenApiKeySettings => return self.open_api_key_settings(),
            Message::SignIn => return self.submit_sign_in(),
            Message::CredentialsLoaded(Some(credentials)) => {
                if !self.form_edited && !self.signing_in && self.session.is_none() {
                    self.server_url = credentials.server_url;
                    self.auth_mode = credentials.auth_mode;
                    self.email = credentials.email;
                    match credentials.auth_mode {
                        AuthMode::Password => self.password = credentials.secret,
                        AuthMode::ApiKey => self.api_key = credentials.secret,
                    }
                    self.auth_model
                        .activate_position(auth_mode_position(self.auth_mode));
                    if self.can_submit_sign_in() {
                        return self.submit_sign_in();
                    }
                }
            }
            Message::CredentialsLoaded(None) => {}
            Message::CredentialsSaved(result) => match result {
                Ok(()) => self.credential_note = None,
                Err(error) => {
                    tracing::warn!(%error, "could not save credentials");
                    self.credential_note = Some(error);
                }
            },
            Message::CredentialsDeleted(result) => {
                if let Err(error) = result {
                    tracing::warn!(%error, "could not delete saved credentials");
                    if self.session.is_none() {
                        self.sign_in_error = Some(error);
                    }
                }
            }
            Message::SignInSucceeded(session) => {
                let credentials = config::SavedCredentials {
                    server_url: session.server_url.clone(),
                    email: session.email.clone(),
                    auth_mode: session.auth_mode,
                    secret: match session.auth_mode {
                        AuthMode::Password => self.password.clone(),
                        AuthMode::ApiKey => self.api_key.trim().to_string(),
                    },
                };
                self.signing_in = false;
                self.sign_in_error = None;
                self.credential_note = None;
                self.password.clear();
                self.api_key.clear();
                self.server_url = session.server_url.clone();
                self.save_config();
                self.session = Some(session);
                self.sync_state = SyncState::Idle;
                self.eject_state = EjectState::Idle;
                self.camera = camera::scan_connected();
                return save_credentials_task(credentials);
            }
            Message::SignInFailed(error) => {
                self.signing_in = false;
                self.sign_in_error = Some(error);
            }
            Message::SignOut => {
                if matches!(self.sync_state, SyncState::Running { .. }) {
                    return Task::none();
                }
                self.session = None;
                self.sync_state = SyncState::Idle;
                self.eject_state = EjectState::Idle;
                self.password.clear();
                self.api_key.clear();
                self.credential_note = None;
                self.sign_in_error = None;
                return delete_credentials_task();
            }
            Message::CameraChanged(info) => {
                if !matches!(self.sync_state, SyncState::Running { .. }) {
                    if info.is_some() && matches!(self.eject_state, EjectState::Done) {
                        self.eject_state = EjectState::Idle;
                    }
                    self.camera = info;
                }
            }
            Message::RefreshCamera => {
                if !matches!(self.sync_state, SyncState::Running { .. }) {
                    self.camera = camera::scan_connected();
                }
            }
            Message::ToggleUpdateDates(value) => {
                if !matches!(self.sync_state, SyncState::Running { .. }) {
                    self.update_dates = value;
                    self.save_config();
                }
            }
            Message::ToggleWipeWhenFull(value) => {
                if !matches!(self.sync_state, SyncState::Running { .. }) {
                    self.wipe_when_full = value;
                    self.save_config();
                }
            }
            Message::ToggleAutoEject(value) => {
                if !matches!(self.sync_state, SyncState::Running { .. }) {
                    self.auto_eject = value;
                    self.save_config();
                }
            }
            Message::ToggleReencodeVideos(value) => {
                if !matches!(self.sync_state, SyncState::Running { .. }) {
                    self.reencode_videos = value;
                    self.save_config();
                }
            }
            Message::StartSync => return self.start_sync(),
            Message::SyncProgress(progress) => {
                if let SyncState::Running {
                    progress: current, ..
                } = &mut self.sync_state
                {
                    *current = progress;
                }
            }
            Message::CancelSync => {
                if let SyncState::Running {
                    cancel, cancelling, ..
                } = &mut self.sync_state
                {
                    cancel.store(true, Ordering::Relaxed);
                    *cancelling = true;
                }
            }
            Message::SyncFinished(summary) => {
                let completed_cleanly = summary.fatal.is_none()
                    && !summary.cancelled
                    && summary.failed == 0
                    && summary.remove_errors == 0;
                self.sync_state = SyncState::Finished(summary);
                self.camera = camera::scan_connected();
                if completed_cleanly && self.auto_eject && self.camera.is_some() {
                    return self.eject_device();
                }
            }
            Message::EjectDevice => return self.eject_device(),
            Message::EjectFinished(result) => {
                CAMERA_SCANNING_PAUSED.store(false, Ordering::Relaxed);
                match result {
                    Ok(()) => {
                        self.eject_state = EjectState::Done;
                        self.camera = None;
                        self.eject_device_key = None;
                    }
                    Err(error) => {
                        if let Some(key) = self.eject_device_key.take() {
                            automount::unsuppress_device(&key);
                        }
                        tracing::warn!(%error, "could not eject camera");
                        self.eject_state = EjectState::Failed(error);
                    }
                }
            }
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Self::Message> {
        let content = if self.session.is_some() {
            self.signed_in_view()
        } else {
            self.sign_in_view()
        };
        widget::container(
            widget::scrollable(
                widget::container(content)
                    .width(Length::Fill)
                    .align_x(Alignment::Center)
                    .padding(28),
            )
            .width(Length::Fill)
            .height(Length::Fill),
        )
        .class(cosmic::theme::Container::Background)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new(
                    "warn,iced_futures::subscription::tracker=error,winit_wayland::window::state=error,wgpu_hal::gles::egl=error",
                )
            }),
        )
        .init();

    let settings = Settings::default()
        .size(Size::new(700.0, 760.0))
        .size_limits(
            cosmic::iced::advanced::layout::Limits::NONE
                .min_width(520.0)
                .min_height(460.0),
        )
        .transparent(true);

    cosmic::app::run::<App>(settings, ())?;
    Ok(())
}
