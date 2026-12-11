# SPDX-License-Identifier: MIT
# Device-independent AOSP product fragment for andy. Inherit it from the device
# product makefile:
#   $(call inherit-product, vendor/andy/build/andy.mk)
#
# Component names follow spec/naming.yaml.

PRODUCT_PACKAGES += \
    AndyFramework \
    privapp_whitelist_org.andy.framework \
    AndySurface \
    libandy_surface \
    privapp_whitelist_org.andy.surface \
    AndyFrameworksOverlay \
    andy-supervisor \
    andy_pipewire_aaudio_conf \
    andy_makepkg_conf \
    andy_bootstrap_arch \
    andy-venus

# privapp_whitelist_* install
#   /system_ext/etc/permissions/privapp-permissions-org.andy.framework.xml
#   /system_ext/etc/permissions/privapp-permissions-org.andy.surface.xml

BOARD_PLAT_PRIVATE_SEPOLICY_DIR += \
    vendor/andy/framework/sepolicy \
    vendor/andy/surface/sepolicy \
    vendor/andy/supervisor/sepolicy \
    vendor/andy/backends/andy-universal/sepolicy

# 4 KB and 16 KB kernel page sizes
PRODUCT_MAX_PAGE_SIZE_SUPPORTED ?= 16384
PRODUCT_NO_BIONIC_PAGE_SIZE_MACRO := true

PRODUCT_SYSTEM_EXT_PROPERTIES += \
    ro.andy.adb_default=0
