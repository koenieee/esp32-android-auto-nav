#!/bin/sh

# Enable SPI
if ! grep -q "dtparam=spi=on" ${TARGET_DIR}/boot/config.txt; then
    echo "dtparam=spi=on" >> ${TARGET_DIR}/boot/config.txt
fi

# Enable UART
if ! grep -q "enable_uart=1" ${TARGET_DIR}/boot/config.txt; then
    echo "enable_uart=1" >> ${TARGET_DIR}/boot/config.txt
fi

# Set GPU memory
if ! grep -q "gpu_mem=64" ${TARGET_DIR}/boot/config.txt; then
    echo "gpu_mem=64" >> ${TARGET_DIR}/boot/config.txt
fi
