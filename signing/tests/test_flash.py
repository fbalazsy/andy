#!/usr/bin/env python3
import importlib.machinery
import importlib.util
import stat
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
FLASH_SCRIPT = REPO / "signing" / "andy-flash"


def load_flash_module():
    loader = importlib.machinery.SourceFileLoader("andy_flash", str(FLASH_SCRIPT))
    spec = importlib.util.spec_from_loader("andy_flash", loader)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    loader.exec_module(mod)
    return mod


class TestAndyFlash(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.mod = load_flash_module()

    def test_tier_a_device_hard_blocks_relock_plan(self):
        with tempfile.TemporaryDirectory() as tmp_s:
            tmp = Path(tmp_s)
            toml = tmp / "device.toml"
            toml.write_text(
                '[identity]\ncodename = "ref_tier_a"\nmanufacturer = "ExampleOEM"\nmodel = "REF-A"\n'
                '[support]\ntier = "tier-a"\nrelock_allowed = false\nrelock_confidence = "forbidden"\n'
                '[treble]\ndynamic_partitions = true\nvndk_version = "34"\n',
                encoding="utf-8",
            )
            bundle = tmp / "bundle"
            bundle.mkdir()
            (bundle / "system.img").write_bytes(b"fake")
            spec = self.mod.load_device_spec(toml)
            with self.assertRaises(PermissionError):
                self.mod.render_flash_plan(spec, bundle, None, "_a", want_relock=True)

    def test_tier_s_device_generates_plan_and_mode_600_state(self):
        with tempfile.TemporaryDirectory() as tmp_s:
            tmp = Path(tmp_s)
            dev_toml = tmp / "device.toml"
            dev_toml.write_text(
                '[identity]\ncodename = "ref_tier_s"\nmanufacturer = "ExampleOEM"\nmodel = "REF-S"\n'
                '[support]\ntier = "tier-s"\nrelock_allowed = true\nrelock_confidence = "verified"\n'
                '[treble]\ndynamic_partitions = true\nvndk_version = "34"\n',
                encoding="utf-8",
            )
            bundle = tmp / "bundle"
            bundle.mkdir()
            (bundle / "system.img").write_bytes(b"sys")
            (bundle / "system_ext.img").write_bytes(b"sysext")
            (bundle / "product.img").write_bytes(b"prod")
            (bundle / "vbmeta.img").write_bytes(b"vbm")
            (bundle / "vbmeta_system.img").write_bytes(b"vbms")
            (bundle / "avb_custom_key.bin").write_bytes(b"K" * 1032)
            state_file = tmp / "flash-state.json"

            rc = self.mod.main([
                "--device-toml", str(dev_toml),
                "--bundle-dir", str(bundle),
                "--slot", "_b",
                "--relock",
                "--offline",
                "--state-file", str(state_file),
            ])
            self.assertEqual(rc, 0)
            self.assertTrue(state_file.is_file())
            mode = stat.S_IMODE(state_file.stat().st_mode)
            self.assertEqual(mode, 0o600)


if __name__ == "__main__":
    unittest.main()
