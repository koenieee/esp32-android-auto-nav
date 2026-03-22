#!/bin/sh

BOARD_DIR="$(dirname $0)"

# Ensure /boot exists (Buildroot might have it as a symlink or not created yet)
mkdir -p ${TARGET_DIR}/boot

# Create or update config.txt in binaries dir
CONFIG_TXT="${BINARIES_DIR}/rpi-firmware/config.txt"

# Pi Zero 2 W config:
# - NO miniuart-bt: BT stays on PL011 (ttyAMA0), initialized by S45rpi-bluetooth (hciattach)
# - dwc2 in peripheral mode for USB gadget (serial/ethernet)
# - SPI enabled for ESP32 display link
cat <<EOF > "${CONFIG_TXT}"
# Pi Zero 2 W Config
kernel=kernel8.img
arm_64bit=1
enable_uart=1
dtoverlay=dwc2,dr_mode=peripheral
dtparam=spi=on
dtoverlay=vc4-kms-v3d
gpu_mem=64
# Swap BT to mini UART (ttyS0), freeing PL011 (ttyAMA0) for GPIO header.
# hciattach manages BT on ttyS0 with GPIO 42 reset for power-cycle reliability.
dtoverlay=miniuart-bt
# Fix mini UART clock — without this, baud rate drifts with CPU frequency
core_freq=250
EOF

# Copy to target boot as well for consistency
cp "${CONFIG_TXT}" "${TARGET_DIR}/boot/config.txt"

# Create cmdline.txt
# - console=tty1 for HDMI output
# - No serial0 console (ttyAMA0 is used by Bluetooth)
echo "root=/dev/mmcblk0p2 rootwait console=tty1" > "${BINARIES_DIR}/rpi-firmware/cmdline.txt"

# Fix inittab: remove any existing serial gettys, add HDMI + USB gadget serial
sed -i '/ttyAMA0/d' "${TARGET_DIR}/etc/inittab"
sed -i '/ttyS0/d' "${TARGET_DIR}/etc/inittab"
sed -i '/ttyGS0/d' "${TARGET_DIR}/etc/inittab"
sed -i '/tty1.*getty/d' "${TARGET_DIR}/etc/inittab"
# HDMI console (keyboard login)
echo "tty1::respawn:/sbin/getty -L tty1 0 vt100" >> "${TARGET_DIR}/etc/inittab"

# Remove USB gadget serial init script (not needed with keyboard+HDMI)
rm -f "${TARGET_DIR}/etc/init.d/S30usb-gadget"

# Keep S45rpi-bluetooth — hciattach manages BT init with GPIO reset for power-cycle reliability.
# Kernel serdev (CONFIG_SERIAL_DEV_BUS) is explicitly disabled in linux-gadget.config,
# so hci_uart_bcm won't auto-probe and ttyAMA0 stays available as a char device.

# Remove NetworkManager and ModemManager — we don't need them.
# WiFi is managed by wpa_supplicant + P2P GO (S50wifi-p2p) for Android Auto.
# Buildroot doesn't clean up deselected packages from the target, so we do it here.
rm -f "${TARGET_DIR}/etc/init.d/S45network-manager"
rm -f "${TARGET_DIR}/etc/init.d/S44modem-manager"
rm -f "${TARGET_DIR}/etc/init.d/S50wifi-ap"
# Remove default dnsmasq init — we start dnsmasq ourselves in S50wifi-p2p
rm -f "${TARGET_DIR}/etc/init.d/S80dnsmasq"
# Remove hostapd — conflicts with P2P GO on single-radio BCM43430
rm -f "${TARGET_DIR}/usr/sbin/hostapd"
rm -f "${TARGET_DIR}/etc/init.d/S*hostapd*"
rm -f "${TARGET_DIR}/usr/sbin/NetworkManager"
rm -f "${TARGET_DIR}/usr/bin/nmcli"
rm -f "${TARGET_DIR}/usr/bin/nmtui"
rm -rf "${TARGET_DIR}/etc/NetworkManager"
rm -rf "${TARGET_DIR}/usr/lib/NetworkManager"
rm -rf "${TARGET_DIR}/var/lib/NetworkManager"
rm -f "${TARGET_DIR}/usr/sbin/ModemManager"
rm -rf "${TARGET_DIR}/usr/lib/ModemManager"

# Remove broken clm_blob if present (BCM43430 doesn't use one)
rm -f "${TARGET_DIR}/lib/firmware/brcm/brcmfmac43430-sdio.clm_blob"

# Remove stale .hcd.bak file
rm -f "${TARGET_DIR}/lib/firmware/brcm/BCM43430A1.hcd.bak"

# Generate modules.dep so modprobe works on the target
KVER=$(ls "${TARGET_DIR}/lib/modules/" 2>/dev/null | head -1)
if [ -n "${KVER}" ]; then
    /sbin/depmod -a -b "${TARGET_DIR}" "${KVER}" 2>/dev/null || true
fi

# Rename Image to kernel8.img (required for arm_64bit=1)
if [ -f "${BINARIES_DIR}/Image" ]; then
    mv ${BINARIES_DIR}/Image ${BINARIES_DIR}/kernel8.img
fi

