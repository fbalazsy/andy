# SPDX-License-Identifier: MIT
# Device-independent AOSP product fragment for andy. Inherit it at the END of
# the device product makefile so the AOSP GUI package filter-out strips bloat
# pulled in by base/device makefiles:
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
    vendor/andy/venus/sepolicy

# Strip duplicate AOSP GUI sample apps and unused background daemons so Android
# runs lean as a headless hardware backend on every target device.
# Core system packages (SystemUI, Settings, PackageInstaller, PermissionController,
# DocumentsUI, WebView, Telephony/Telecom) are intentionally preserved.
PRODUCT_PACKAGES := $(filter-out \
    BasicDreams \
    Browser2 \
    WebViewShell \
    Dialer \
    messaging \
    Launcher3 \
    Launcher3QuickStep \
    TrebuchetQuickStep \
    SetupWizard \
    LineageSetupWizard \
    EasterEgg \
    Gallery2 \
    LiveWallpapersPicker \
    Music \
    PhotoTable \
    DeskClock \
    Camera2 \
    LatinIME \
    Contacts \
    Calendar \
    ExactCalculator \
    MusicFX \
    PrintSpooler \
    PrintRecommendationService \
    BuiltInPrintService \
    BookmarkProvider \
    WallpaperBackup \
    WallpaperCropper \
    BackupRestoreConfirmation \
    LocalTransport \
    SharedStorageBackup \
    CallLogBackup \
    ManagedProvisioning \
    DynamicSystemInstallationService \
    DeviceDiagnostics \
    DeviceAsWebcam \
    BluetoothMidiService \
    UserDictionaryProvider \
    HTMLViewer \
    SoundPicker \
    AccessibilityMenu \
    AvatarPicker \
    StorageManager \
    PrivateSpace \
    SettingsIntelligence, \
    $(PRODUCT_PACKAGES))

# Minimal runtime footprint & ART heap tuning (device-agnostic).
PRODUCT_MINIMIZE_JAVA_DEBUG_INFO := true
PRODUCT_ART_TARGET_INCLUDE_DEBUG_BUILD := false

PRODUCT_PRODUCT_PROPERTIES += \
    net.tethering.noprovisioning=true \
    dalvik.vm.heapmaxfree=8m \
    dalvik.vm.heapminfree=2m \
    dalvik.vm.heaputilization=0.75 \
    persist.sys.strictmode.disable=true

# 4 KB and 16 KB kernel page sizes
PRODUCT_MAX_PAGE_SIZE_SUPPORTED ?= 16384
PRODUCT_NO_BIONIC_PAGE_SIZE_MACRO := true

PRODUCT_SYSTEM_EXT_PROPERTIES += \
    ro.andy.adb_default=0 \
    ro.setupwizard.mode=DISABLED \
    ro.andy.phantom_killer=disabled \
    persist.sys.fflag.override.settings_enable_monitor_phantom_procs=false \
    persist.device_config.activity_manager_native_boot.use_freezer=true \
    persist.device_config.activity_manager_native_boot.freeze_debounce_timeout=10000 \
    persist.device_config.attention_manager_service.enable_flip_to_screen_off=false
