# SPDX-License-Identifier: MIT
# Device-agnostic AOSP product fragment for the `andy` Linux-on-Android substrate.
# Inherit from your target device product makefile:
#   $(call inherit-product, vendor/andy/build/andy.mk)

PRODUCT_PACKAGES += \
    AndyAgentCore \
    privapp_whitelist_org.andy.agentcore \
    AndySurfaceHost \
    AndyFrameworksOverlay \
    libandy_surface_host \
    privapp_whitelist_org.andy.surfacehost \
    andy-linuxd \
    andy_pipewire_aaudio_conf \
    andy_makepkg_conf \
    andy_bootstrap_arch \
    andy-universal

BOARD_PLAT_PRIVATE_SEPOLICY_DIR += \
    vendor/andy/agent-core/aosp/sepolicy \
    vendor/andy/surface-host/sepolicy \
    vendor/andy/linuxd/sepolicy \
    vendor/andy/backends/andy-universal/sepolicy

# Support both 4 KB and 16 KB kernel page sizes
PRODUCT_MAX_PAGE_SIZE_SUPPORTED ?= 16384
PRODUCT_NO_BIONIC_PAGE_SIZE_MACRO := true

PRODUCT_SYSTEM_EXT_PROPERTIES += \
    ro.andy.adb_default=0
