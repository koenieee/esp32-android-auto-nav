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
PI_HEADUNIT_DEPENDENCIES = host-rustc host-pkgconf openssl dbus bluez5_utils network-manager protobuf ffmpeg

# Sync local dependency (spi-protocol)
define PI_HEADUNIT_SYNC_SPI_PROTOCOL
	rsync -av $(BR2_EXTERNAL_PI_HEADUNIT_PATH)/../spi-protocol $(@D)/..
endef
PI_HEADUNIT_PRE_BUILD_HOOKS += PI_HEADUNIT_SYNC_SPI_PROTOCOL

# Create compiler wrappers to force flags
define PI_HEADUNIT_CREATE_WRAPPERS
	echo '#!/bin/sh' > $(@D)/gcc-wrapper
	echo 'exec $(TARGET_CC) $(TARGET_CFLAGS) -march=armv8-a+simd -D__ARM_NEON "$$@"' >> $(@D)/gcc-wrapper
	chmod +x $(@D)/gcc-wrapper
	
	echo '#!/bin/sh' > $(@D)/g++-wrapper
	echo 'exec $(TARGET_CXX) $(TARGET_CXXFLAGS) -march=armv8-a+simd -D__ARM_NEON "$$@"' >> $(@D)/g++-wrapper
	chmod +x $(@D)/g++-wrapper
endef
PI_HEADUNIT_PRE_BUILD_HOOKS += PI_HEADUNIT_CREATE_WRAPPERS

# Cargo build command
PI_HEADUNIT_CARGO_ENV = \
	CARGO_HOME=$(HOST_DIR)/share/cargo \
	CRATE_CC_NO_DEFAULTS=1 \
	PKG_CONFIG_ALLOW_CROSS=1 \
	PKG_CONFIG_SYSROOT_DIR=$(STAGING_DIR) \
	PKG_CONFIG_PATH=$(STAGING_DIR)/usr/lib/pkgconfig:$(STAGING_DIR)/usr/share/pkgconfig \
	AR_aarch64_unknown_linux_gnu=$(TARGET_AR) \
	CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=$(TARGET_CC) \
	CC_aarch64_unknown_linux_gnu=$(TARGET_CC) \
	CXX_aarch64_unknown_linux_gnu=$(TARGET_CXX) \
	CC_aarch64-unknown-linux-gnu=$(TARGET_CC) \
	CXX_aarch64-unknown-linux-gnu=$(TARGET_CXX) \
	AWS_LC_SYS_NO_ASM=1 \
	BINDGEN_EXTRA_CLANG_ARGS="$(TARGET_CFLAGS) --target=aarch64-linux-gnu -I$(STAGING_DIR)/usr/include" \
	LDFLAGS_aarch64_unknown_linux_gnu="$(TARGET_LDFLAGS)"

define PI_HEADUNIT_BUILD_CMDS
	$(TARGET_MAKE_ENV) env $(PI_HEADUNIT_CARGO_ENV) \
		cargo build \
		--manifest-path $(@D)/Cargo.toml \
		--target aarch64-unknown-linux-gnu
endef

# Install the binary to target
define PI_HEADUNIT_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/target/aarch64-unknown-linux-gnu/debug/pi-headunit \
		$(TARGET_DIR)/usr/bin/pi-headunit
endef

$(eval $(generic-package))
