APP_ID := tech.jptr.MiniCamImmich
MANIFEST := tech.jptr.MiniCamImmich.yaml
BUILD_DIR := build-dir
STATE_DIR := .flatpak-builder
VENDOR_STAMP := build-aux/flatpak/.vendor-stamp

.PHONY: help run flatpak flatpak-sources clean

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2}'

run: ## Run the app locally with cargo
	cargo run

flatpak: flatpak-sources ## Build and install the Flatpak
	flatpak-builder --user --install --force-clean --assumeyes \
		--disable-rofiles-fuse --state-dir=$(STATE_DIR) $(BUILD_DIR) $(MANIFEST)

flatpak-sources: $(VENDOR_STAMP) ## Vendor dependencies for an offline Flatpak build

$(VENDOR_STAMP): Cargo.toml Cargo.lock
	cargo vendor --locked build-aux/flatpak/vendor > build-aux/flatpak/cargo-config.toml
	touch $(VENDOR_STAMP)

clean: ## Remove Flatpak build and state directories
	rm -rf $(BUILD_DIR) $(STATE_DIR)
