"""Forced SSH command for immutable source archives and private TURN configuration."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile

ROOT = Path('/opt/podetelar')


def read_turn_config(stream):
    """Read the bounded private header before reading or hashing any source bytes."""
    mode = stream.readline(7)
    if mode == b'clear\n':
        return mode
    if mode != b'set\n':
        raise SystemExit('Invalid TURN configuration header')
    key_id = stream.readline(34)
    key_secret = stream.readline(66)
    if not re.fullmatch(rb'[a-f0-9]{32}\n', key_id) or not re.fullmatch(rb'[a-f0-9]{64}\n', key_secret):
        raise SystemExit('Invalid TURN credentials')
    return mode + key_id + key_secret


def receive(command, stream):
    if command == 'capabilities':
        print('turn-v1')
        return
    if command == 'current':
        current = (ROOT / 'current').resolve().name
        if not re.fullmatch(r'[a-f0-9]{40}', current):
            raise SystemExit('Active release has no commit identity')
        print(current)
        return
    match = re.fullmatch(r'(deploy|deploy-turn-v1) ([a-f0-9]{40})', command)
    if not match:
        raise SystemExit('Unsupported deployment command')
    operation, sha = match.groups()
    turn = read_turn_config(stream) if operation == 'deploy-turn-v1' else None
    deploy(sha, stream, turn)


def deploy(sha, stream, turn):
    import fcntl

    os.umask(0o077)
    with (ROOT / 'cd/work/deploy.lock').open('a') as lock:
        # Serialize deployments; never interrupt an activation for a newer commit.
        fcntl.flock(lock, fcntl.LOCK_EX)
        with tempfile.TemporaryFile() as archive:
            size = 0
            digest = hashlib.sha256()
            while chunk := stream.read(1024 * 1024):
                size += len(chunk)
                if size > 100 * 1024 * 1024:
                    raise SystemExit('Source archive exceeds limit')
                archive.write(chunk)
                digest.update(chunk)
            archive.seek(0)
            release = ROOT / 'releases' / sha
            if release.exists():
                if (release / '.cd-archive.sha256').read_text() != digest.hexdigest():
                    raise SystemExit('Immutable release already exists with different source')
            else:
                stage = Path(tempfile.mkdtemp(prefix='source-', dir=ROOT / 'cd/work'))
                with tarfile.open(fileobj=archive, mode='r:gz') as source:
                    members = source.getmembers()
                    if sum(m.size for m in members) > 256 * 1024 * 1024 or len(members) > 10000:
                        raise SystemExit('Expanded source exceeds limit')
                    for member in members:
                        path = Path(member.name)
                        if (path.is_absolute() or '..' in path.parts or not (member.isfile() or member.isdir())
                                or path.parts[0] in ('.git', '.local', 'data', '.env')):
                            raise SystemExit('Unexpected source archive entry')
                    source.extractall(stage, members=members, filter='data')
                (stage / '.cd-archive.sha256').write_text(digest.hexdigest())
                stage.rename(release)
            args = ['bash', str(release / 'deploy/production/cd.sh'), sha]
            if turn is not None:
                args.append('--turn-config-stdin')
            subprocess.run(args, input=turn, check=True)


if __name__ == '__main__':
    receive(os.environ.get('SSH_ORIGINAL_COMMAND', ''), sys.stdin.buffer)
