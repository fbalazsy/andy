import importlib.machinery
import importlib.util
import tempfile
import unittest
from pathlib import Path

AVB_PATH = Path(__file__).resolve().parent.parent / "andy-avb"
_loader = importlib.machinery.SourceFileLoader("andy_avb", str(AVB_PATH))
_spec = importlib.util.spec_from_loader("andy_avb", _loader)
assert _spec is not None
avb = importlib.util.module_from_spec(_spec)
sys_mod = __import__("sys")
sys_mod.modules["andy_avb"] = avb
_loader.exec_module(avb)


class TestAndyAvb(unittest.TestCase):
    def test_tier_a_device_is_hard_blocked_from_relock(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dev_toml = Path(tmp) / "device.toml"
            dev_toml.write_text(
                '[identity]\ncodename = "ref_tier_a"\n[support]\ntier = "tier-a"\nrelock_allowed = false\n',
                encoding="utf-8",
            )
            with self.assertRaises(PermissionError):
                avb.check_tier_s_allowed(dev_toml)

    def test_tier_s_device_allows_relock_check(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dev_toml = Path(tmp) / "device.toml"
            dev_toml.write_text(
                '[identity]\ncodename = "ref_tier_s"\n[support]\ntier = "tier-s"\nrelock_allowed = true\nrelock_confidence = "verified"\n',
                encoding="utf-8",
            )
            avb.check_tier_s_allowed(dev_toml)


if __name__ == "__main__":
    unittest.main()
