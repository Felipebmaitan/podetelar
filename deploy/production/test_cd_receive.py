import importlib.util
import io
from pathlib import Path
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    'cd_receive', Path(__file__).with_name('cd-receive.py')
)
receiver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(receiver)


class ReceiveTests(unittest.TestCase):
    sha = 'a' * 40
    source = b'\x1f\x8bfixture-source-archive'
    configured = b'set\n' + b'c' * 32 + b'\n' + b'd' * 64 + b'\n'

    def test_turn_input_is_separate_from_the_immutable_archive(self):
        for header in (self.configured, b'clear\n'):
            with self.subTest(mode=header.splitlines()[0]):
                stream = io.BytesIO(header + self.source)
                with patch.object(receiver, 'deploy') as deploy:
                    receiver.receive(f'deploy-turn-v1 {self.sha}', stream)
                deploy.assert_called_once_with(self.sha, stream, header)
                self.assertEqual(stream.read(), self.source)

    def test_bad_turn_input_cannot_stage_source(self):
        for header in (b'', b'set\n', b'clearance\n', b'set\n' + b'a' * 33 + b'\n'):
            with self.subTest(header=header), patch.object(receiver, 'deploy') as deploy:
                with self.assertRaisesRegex(SystemExit, 'Invalid TURN'):
                    receiver.receive(f'deploy-turn-v1 {self.sha}', io.BytesIO(header))
                deploy.assert_not_called()

    def test_legacy_bootstrap_keeps_the_original_archive_protocol(self):
        stream = io.BytesIO(self.source)
        with patch.object(receiver, 'deploy') as deploy:
            receiver.receive(f'deploy {self.sha}', stream)
        deploy.assert_called_once_with(self.sha, stream, None)
        self.assertEqual(stream.read(), self.source)
