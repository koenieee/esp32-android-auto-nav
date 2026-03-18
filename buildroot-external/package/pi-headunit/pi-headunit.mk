################################################################################
#
# pi-headunit
#
################################################################################

PI_HEADUNIT_VERSION = 0.1.0
PI_HEADUNIT_SITE = $(BR2_EXTERNAL_PI_HEADUNIT_PATH)/../pi-headunit
PI_HEADUNIT_SITE_METHOD = local
PI_HEADUNIT_LICENSE = LGPL-3.0-or-later
PI_HEADUNIT_LICENSE_FILES = LICENSE

# Ensure dependencies are built
PI_HEADUNIT_DEPENDENCIES = host-rustc openssl dbus bluez5_utils network-manager protobuf ffmpeg

# Cargo build command
define PI_HEADUNIT_BUILD_CMDS
	$(TARGET_MAKE_ENV) $(CARGO_HOME_MANAGE) cargo build \
		--manifest-path $(@D)/Cargo.toml \
		--release \
		--target aarch64-unknown-linux-gnu
endef

# Install the binary to target
define PI_HEADUNIT_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/target/aarch64-unknown-linux-gnu/release/pi-headunit \
		$(TARGET_DIR)/usr/bin/pi-headunit
endef

$(eval $(generic-package))
