import importlib.machinery
import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

PROBE_PATH = Path(__file__).resolve().parent.parent / "andy-probe"
_loader = importlib.machinery.SourceFileLoader("andy_probe", str(PROBE_PATH))
_spec = importlib.util.spec_from_loader("andy_probe", _loader)
assert _spec is not None
probe = importlib.util.module_from_spec(_spec)
sys.modules["andy_probe"] = probe
_loader.exec_module(probe)


class TestAndyProbe(unittest.TestCase):
    def test_refphone_classified_as_tier_s_qcom(self) -> None:
        props = {
            "ro.product.manufacturer": "ExampleOEM",
            "ro.product.brand": "ExampleOEM",
            "ro.product.model": "A065",
            "ro.product.vendor.device": "RefPhone",
            "ro.board.platform": "taro",
            "ro.soc.manufacturer": "QTI",
            "ro.soc.model": "SM8475",
            "ro.product.cpu.abilist64": "arm64-v8a",
            "ro.treble.enabled": "true",
            "ro.build.ab_update": "true",
            "ro.virtual_ab.enabled": "true",
            "ro.boot.dynamic_partitions": "true",
            "ro.board.first_api_level": "33",
            "ro.vendor.api_level": "33",
            "ro.build.version.sdk": "36",
            "ro.build.version.release": "16",
            "ro.boot.verifiedbootstate": "green",
            "ro.boot.flash.locked": "1",
            "ro.oem_unlock_supported": "1",
            "ro.boot.vbmeta.avb_version": "1.2",
        }
        p = probe.build_profile(
            props,
            page_size=4096,
            serial_hash="deadbeef",
            packages=["com.example.bank", "com.example.bank.auth", "com.android.settings"],
            overlay_apks=["/product/overlay/NothingFrameworkResOverlay.apk"],
        )
        self.assertEqual(p.support_tier, "tier-s")
        self.assertTrue(p.relock_allowed)
        self.assertEqual(p.relock_confidence, "community")
        self.assertEqual(p.soc_family, "qcom")
        self.assertEqual(p.hw_soc_module, "hw-soc-qcom")
        self.assertTrue(p.needs_vndk_apex)
        self.assertFalse(p.needs_16k_alignment)
        self.assertEqual(p.banking_packages, ["com.example.bank", "com.example.bank.auth"])

        toml = probe.render_device_toml(p)
        self.assertIn('tier = "tier-s"', toml)
        self.assertIn('hw_module = "hw-soc-qcom"', toml)
        rro = probe.render_rro_manifest(p)
        self.assertIn('android:requiredSystemPropertyValue="RefPhone"', rro)

    def test_unsupported_device_hard_blocks_relock(self) -> None:
        props = {
            "ro.product.vendor.device": "Pacman",
            "ro.soc.manufacturer": "Mediatek",
            "ro.board.platform": "mt6886",
            "ro.product.cpu.abilist64": "arm64-v8a",
            "ro.treble.enabled": "true",
            "ro.boot.dynamic_partitions": "true",
            "ro.oem_unlock_supported": "1",
        }
        p = probe.build_profile(props, 4096, "11223344", [], [])
        self.assertEqual(p.support_tier, "tier-a")
        self.assertFalse(p.relock_allowed)
        self.assertEqual(p.relock_confidence, "forbidden")
        self.assertEqual(p.soc_family, "mtk")
        self.assertEqual(p.hw_soc_module, "hw-soc-mtk")

    def test_pixel_16k_pages_verified_tier_s_tensor(self) -> None:
        props = {
            "ro.product.manufacturer": "Google",
            "ro.product.vendor.device": "caiman",
            "ro.board.platform": "zumapro",
            "ro.soc.manufacturer": "Google",
            "ro.soc.model": "Tensor G4",
            "ro.product.cpu.abilist64": "arm64-v8a",
            "ro.treble.enabled": "true",
            "ro.boot.dynamic_partitions": "true",
            "ro.board.first_api_level": "35",
            "ro.oem_unlock_supported": "1",
        }
        p = probe.build_profile(props, 16384, "aabbccdd", [], [])
        self.assertEqual(p.support_tier, "tier-s")
        self.assertTrue(p.relock_allowed)
        self.assertEqual(p.relock_confidence, "verified")
        self.assertEqual(p.soc_family, "tensor")
        self.assertTrue(p.needs_16k_alignment)
        self.assertFalse(p.needs_vndk_apex)

    def test_sensitive_props_redacted_and_dump_cli_works(self) -> None:
        raw = "\n".join(
            [
                "[ro.product.device]: [bluejay]",
                "[ro.serialno]: [SECRET12345]",
                "[persist.radio.imei]: [999999999999999]",
                "[ro.board.platform]: [gs101]",
                "[ro.product.cpu.abilist64]: [arm64-v8a]",
                "[ro.treble.enabled]: [true]",
                "[ro.boot.dynamic_partitions]: [true]",
            ]
        )
        parsed = probe.parse_getprop_text(raw)
        self.assertNotIn("ro.serialno", parsed)
        self.assertNotIn("persist.radio.imei", parsed)

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            dump = tmp_path / "dump.txt"
            dump.write_text(raw, encoding="utf-8")
            rc = probe.main(
                ["--from-dump", str(dump), "--repo-root", str(tmp_path), "--write-device"]
            )
            self.assertEqual(rc, 0)
            self.assertTrue((tmp_path / "devices" / "bluejay" / "device.toml").exists())
            self.assertTrue((tmp_path / "devices" / "bluejay" / "rro" / "AndroidManifest.xml").exists())


if __name__ == "__main__":
    unittest.main()
