import os
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

import arm


_VALID_HEX = "A1b2C3d4" * 8
_VALID_LOWER = f"0x{_VALID_HEX.lower()}"
_DUMMY_KEY = "0x" + ("11" * 32)
_DUMMY_FUNDER = "0x" + ("22" * 20)


class _FakeBuilderConfig:
    def __init__(self, builder_address: str = "", builder_code: str = ""):
        self.builder_address = builder_address
        self.builder_code = builder_code


def _install_fake_clob(client_cls):
    pkg = types.ModuleType("py_clob_client_v2")
    clob_types = types.ModuleType("py_clob_client_v2.clob_types")
    pkg.ClobClient = client_cls
    pkg.clob_types = clob_types
    clob_types.BuilderConfig = _FakeBuilderConfig
    return {
        "py_clob_client_v2": pkg,
        "py_clob_client_v2.clob_types": clob_types,
    }


class ArmedExecutorBuilderCodeTests(unittest.TestCase):
    def setUp(self):
        self._tmpdir = tempfile.TemporaryDirectory()
        self._orig_kill = arm.KILL_FILE
        self._orig_journal = arm.JOURNAL_FILE
        arm.KILL_FILE = Path(self._tmpdir.name) / "KILL"
        arm.JOURNAL_FILE = Path(self._tmpdir.name) / "arm-journal.ndjson"

    def tearDown(self):
        arm.KILL_FILE = self._orig_kill
        arm.JOURNAL_FILE = self._orig_journal
        self._tmpdir.cleanup()

    def _base_env(self, **extra):
        env = {
            "PM_PRIVATE_KEY": _DUMMY_KEY,
            "PM_FUNDER": _DUMMY_FUNDER,
            "PM_SIGNATURE_TYPE": "1",
        }
        env.update(extra)
        return env

    def test_unset_or_blank_omits_builder_config(self):
        for val in ("", "   \t\n "):
            mock_instance = MagicMock()
            mock_instance.create_or_derive_api_key.return_value = {"apiKey": "k"}
            mock_cls = MagicMock(return_value=mock_instance)
            with patch.dict(os.environ, self._base_env(PM_BUILDER_CODE=val, POLYMARKET_BUILDER_CODE=val), clear=True), \
                 patch.dict(sys.modules, _install_fake_clob(mock_cls)):
                ex = arm.ArmedExecutor()
            self.assertIs(ex.client, mock_instance)
            _, kwargs = mock_cls.call_args
            self.assertNotIn("builder_config", kwargs)
            mock_instance.create_or_derive_api_key.assert_called_once()
            mock_instance.set_api_creds.assert_called_once()

    def test_pm_builder_code_normalized_and_takes_precedence(self):
        alt_hex = "B2c3D4e5" * 8
        mock_instance = MagicMock()
        mock_instance.create_or_derive_api_key.return_value = {"apiKey": "k"}
        mock_cls = MagicMock(return_value=mock_instance)
        with patch.dict(
            os.environ,
            self._base_env(PM_BUILDER_CODE=f"  0X{_VALID_HEX} ", POLYMARKET_BUILDER_CODE=alt_hex),
            clear=True,
        ), patch.dict(sys.modules, _install_fake_clob(mock_cls)):
            arm.ArmedExecutor()
        _, kwargs = mock_cls.call_args
        self.assertIn("builder_config", kwargs)
        self.assertEqual(kwargs["builder_config"].builder_code, _VALID_LOWER)

    def test_polymarket_builder_code_fallback_works_without_prefix(self):
        mock_instance = MagicMock()
        mock_instance.create_or_derive_api_key.return_value = {"apiKey": "k"}
        mock_cls = MagicMock(return_value=mock_instance)
        with patch.dict(
            os.environ,
            self._base_env(POLYMARKET_BUILDER_CODE=f" {_VALID_HEX} "),
            clear=True,
        ), patch.dict(sys.modules, _install_fake_clob(mock_cls)):
            arm.ArmedExecutor()
        _, kwargs = mock_cls.call_args
        self.assertIn("builder_config", kwargs)
        self.assertEqual(kwargs["builder_config"].builder_code, _VALID_LOWER)

    def test_invalid_or_zero_builder_code_warns_and_is_ignored(self):
        bad_values = (
            "not-hex",
            "0x1234",
            "0x" + ("ab" * 33),
            "0x" + ("0" * 64),
            "0" * 64,
        )
        for bad in bad_values:
            mock_instance = MagicMock()
            mock_instance.create_or_derive_api_key.return_value = {"apiKey": "k"}
            mock_cls = MagicMock(return_value=mock_instance)
            with patch.dict(os.environ, self._base_env(PM_BUILDER_CODE=bad), clear=True), \
                 patch.dict(sys.modules, _install_fake_clob(mock_cls)), \
                 self.assertLogs(arm.logger, level="WARNING"):
                arm.ArmedExecutor()
            _, kwargs = mock_cls.call_args
            self.assertNotIn("builder_config", kwargs)

    def test_incompatible_client_signature_warns_and_skips_builder_config(self):
        class LegacyClient:
            def __init__(self, host, chain_id, key=None, signature_type=None, funder=None):
                self.args = (host, chain_id, key, signature_type, funder)

            def create_or_derive_api_key(self):
                return {"apiKey": "k"}

            def set_api_creds(self, creds):
                self.creds = creds

        with patch.dict(os.environ, self._base_env(PM_BUILDER_CODE=_VALID_LOWER), clear=True), \
             patch.dict(sys.modules, _install_fake_clob(LegacyClient)), \
             self.assertLogs(arm.logger, level="WARNING"):
            ex = arm.ArmedExecutor()
        self.assertIsInstance(ex.client, LegacyClient)
        self.assertEqual(ex.client.creds, {"apiKey": "k"})


if __name__ == "__main__":
    unittest.main()
