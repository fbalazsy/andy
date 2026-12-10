# AOSP Integration (`build/andy.mk`)

To include the `andy` Android-side substrate in an AOSP device build:

1. Place or symlink this repository at `vendor/andy` inside your AOSP tree.
2. Inherit `build/andy.mk` from your target device makefile:
   ```makefile
   $(call inherit-product, vendor/andy/build/andy.mk)
   ```
3. Build your target images as usual and verify AVB signing / flash preflight
   with `signing/andy-avb` and `signing/andy-flash`.
