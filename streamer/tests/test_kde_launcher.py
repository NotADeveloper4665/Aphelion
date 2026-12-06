import importlib.util
from pathlib import Path
import stat
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("aphelion_kde", Path(__file__).resolve().parents[2] / "scripts/aphelion-kde.py")
kde = importlib.util.module_from_spec(spec)
spec.loader.exec_module(kde)


class PrivateKdeTests(unittest.TestCase):
    def test_actual_owner_session_addresses_are_never_inherited(self):
        env = {name: "physical" for name in kde.CLEARED}
        env["HOME"] = "/home/example"
        root = Path("/tmp/aphelion-kde.example")
        private = kde.private_env(env, root)
        for key in kde.CLEARED:
            if key != "PULSE_SERVER":
                self.assertNotIn(key, private)
        self.assertEqual(private["XDG_RUNTIME_DIR"], str(root))
        self.assertEqual(private["XDG_DATA_HOME"], str(root / "data"))
        self.assertEqual(private["PULSE_SERVER"], f"unix:{root / 'pulse' / 'native'}")
        self.assertEqual(private["HOME"], "/home/example")

    def test_private_kde_does_not_inherit_sudo_caller_identity(self):
        root = Path("/tmp/aphelion-kde.example")
        sudo = {"SUDO_UID": "1000", "SUDO_GID": "1000",
                "SUDO_USER": "desktop", "SUDO_COMMAND": "/bin/bash"}
        private = kde.private_env(sudo, root)
        self.assertFalse(sudo.keys() & private.keys())

    def test_only_the_requested_private_protocols_are_allowed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            host = Path("/tmp/test-aphelion")
            entry = kde.desktop_entry(root, host, False)
            self.assertIn('Exec="/tmp/test-aphelion"', entry.read_text())
            self.assertIn("zkde_screencast_unstable_v1,org_kde_kwin_fake_input", entry.read_text())
            kde.desktop_entry(root, host, True)
            self.assertNotIn("fake_input", entry.read_text())
            self.assertTrue(entry.is_relative_to(root))
            with self.assertRaises(ValueError):
                kde.desktop_entry(root, Path("/tmp/evil%F"), False)

    def test_audio_config_disables_only_physical_audio_monitors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            kde.isolate_audio_devices(root)
            fragments = list(root.glob("config/wireplumber/wireplumber.conf.d/*.conf"))
            self.assertEqual(len(fragments), 1)
            text = fragments[0].read_text()
            self.assertIn("monitor.alsa = disabled", text)
            self.assertIn("monitor.bluez = disabled", text)
            self.assertNotIn("monitor.v4l2", text)

    def test_invalid_sizes_and_nonprivate_state_are_rejected(self):
        self.assertEqual(kde.parse_size("1280x720"), (1280, 720))
        for value in ("1281x720", "320x160", "1280x4096", "12345x720", ":0"):
            with self.assertRaises(ValueError):
                kde.parse_size(value)
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "state"
            self.assertEqual(kde.private_state(path), path)
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700)
            path.chmod(0o755)
            with self.assertRaises(ValueError):
                kde.private_state(path)


if __name__ == "__main__":
    unittest.main()
