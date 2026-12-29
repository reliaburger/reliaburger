"""Native framing/child execution regressions; actual isolation runs in test-linux.

RB_EXECUTOR_HOST_FIXTURE compiles a separate fixture without clone3/mount setup.
The production embedded helper has no switch to disable isolation.
"""
import os
import pathlib
import socket
import struct
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
TRUNCATED = b'\n[reliaburger: output written after exit truncated]\n'


def text(value):
    raw = value.encode()
    return struct.pack('!I', len(raw)) + raw


def command(sequence, argv, env=(), cwd='/'):
    data = struct.pack('!QIIII', sequence, len(argv), len(env), os.getuid(), os.getgid())
    data += text(cwd) + b''.join(map(text, argv)) + b''.join(map(text, env))
    return struct.pack('!I', len(data)) + data


def exact(connection, count):
    data = b''
    while len(data) < count:
        part = connection.recv(count - len(data))
        if not part:
            raise EOFError('executor ended before its receipt')
        data += part
    return data


class ExecutorProtocol(unittest.TestCase):
    helper_uid = 65536

    @classmethod
    def setUpClass(cls):
        cls.root = tempfile.TemporaryDirectory(prefix='rb-executor-protocol-')
        cls.binary = pathlib.Path(cls.root.name) / 'helper'
        subprocess.run(['cc', '-O2', '-std=c11', '-Wall', '-Wextra', '-Werror',
                        '-DRB_EXECUTOR_HOST_FIXTURE', str(ROOT / 'src/bun/reusable_executor/helper.c'),
                        '-o', str(cls.binary)], check=True, capture_output=True)
        if sys.platform == 'darwin':
            # macOS checks a newly written executable before its first launch.
            # Keep that cold-file check outside the socket receipt deadline.
            warm = subprocess.run([str(cls.binary)], capture_output=True, timeout=30)
            if warm.returncode != 125:
                raise RuntimeError(f'helper argument refusal failed: {warm.returncode}, {warm.stderr!r}')

    @classmethod
    def tearDownClass(cls):
        cls.root.cleanup()

    def setUp(self):
        self.fixture = tempfile.TemporaryDirectory(prefix='rb-executor-socket-')
        self.addCleanup(self.fixture.cleanup)
        self.path = str(pathlib.Path(self.fixture.name) / 'control')
        self.listener = socket.socket(socket.AF_UNIX)
        self.addCleanup(self.listener.close)
        self.listener.bind(self.path)
        self.listener.listen(1)
        self.listener.settimeout(2)
        self.process = subprocess.Popen([str(self.binary), self.path], stderr=subprocess.PIPE)
        self.addCleanup(self.stop_process)
        try:
            self.connection, _ = self.listener.accept()
        except socket.timeout as error:
            status = self.process.poll()
            if status is not None:
                detail = self.process.stderr.read().decode(errors='replace')
                raise RuntimeError(f'helper exited before handshake: {status}, {detail}') from error
            raise RuntimeError(f'helper {self.process.pid} did not connect within the receipt deadline') from error
        self.addCleanup(self.connection.close)
        self.connection.settimeout(2)
        self.assertEqual(exact(self.connection, 8), b'RBEX0001')
        directory = os.open(self.fixture.name, os.O_RDONLY)
        try:
            self.connection.sendmsg([b'F'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS,
                                            struct.pack('i', directory))])
        finally:
            os.close(directory)

    def stop_process(self):
        try:
            self.process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=2)
        self.process.stderr.close()

    def execute(self, sequence, argv, env=(), cwd='/'):
        self.connection.sendall(command(sequence, argv, env, cwd))
        self.assertEqual(exact(self.connection, 9), b"\x01" + struct.pack("!Q", sequence))
        output = {1: b'', 2: b''}
        while True:
            kind, received = struct.unpack('!BQ', exact(self.connection, 9))
            self.assertEqual(received, sequence)
            if kind == 2:
                stream, length = struct.unpack('!BI', exact(self.connection, 5))
                self.assertIn(stream, output)
                self.assertLessEqual(length, 4096)
                output[stream] += exact(self.connection, length)
            elif kind == 3:
                code, = struct.unpack('!i', exact(self.connection, 4))
                break
            else:
                self.fail(f'unexpected frame {kind}')
        self.connection.sendall(b'C' + struct.pack('!Q', sequence))
        self.assertEqual(exact(self.connection, 9), b'\x04' + struct.pack('!Q', sequence))
        return code, output

    def test_distinct_commands_exit_and_do_not_inherit_environment(self):
        code, output = self.execute(1, ['/bin/sh', '-c',
                                       'printf "%s" "$VALUE"; printf err >&2; exit 7'], ['VALUE=first'])
        self.assertEqual((code, output), (7, {1: b'first', 2: b'err'}))
        code, output = self.execute(2, ['/bin/sh', '-c', 'printf "%s" "${VALUE-unset}"'])
        self.assertEqual((code, output), (0, {1: b'unset', 2: b''}))

    def test_fast_exits_preserve_both_output_streams(self):
        for sequence in range(1, 1025):
            code, output = self.execute(sequence, ['/bin/sh', '-c',
                'printf finished; printf diagnostic >&2'])
            # The sequence says how many fast exits passed first (#3324).
            self.assertEqual((code, output), (0, {1: b'finished', 2: b'diagnostic'}),
                             f'command {sequence} of 1024')

    def test_a_command_gets_exactly_the_environment_bun_sent(self):
        code, output = self.execute(1, ['/usr/bin/env'], ['FIRST=1', 'SECOND=two words'])
        self.assertEqual((code, output), (0, {1: b'FIRST=1\nSECOND=two words\n', 2: b''}))

    def test_a_bare_command_name_is_looked_up_on_the_tasks_own_path(self):
        code, output = self.execute(1, ['sh', '-c', 'printf found'], ['PATH=/bin:/usr/bin'])
        self.assertEqual((code, output), (0, {1: b'found', 2: b''}))
        code, output = self.execute(2, ['sh', '-c', 'printf found'], ['PATH=/nonexistent'])
        self.assertEqual((code, output),
                         (127, {1: b'', 2: b'executor command: No such file or directory\n'}))

    def test_a_command_that_cannot_be_executed_reports_its_errno_then_the_next_one_runs(self):
        code, output = self.execute(1, ['/nonexistent/command'])
        self.assertEqual((code, output),
                         (127, {1: b'', 2: b'executor command: No such file or directory\n'}))
        self.assertEqual(self.execute(2, ['/bin/sh', '-c', 'printf next']), (0, {1: b'next', 2: b''}))

    def test_a_missing_working_directory_reports_its_errno_and_runs_nothing(self):
        marker = pathlib.Path(self.fixture.name) / 'must-not-run'
        code, output = self.execute(1, ['/bin/sh', '-c', f'touch {marker}'], cwd='/nonexistent')
        self.assertEqual((code, output),
                         (126, {1: b'', 2: b'executor working directory: No such file or directory\n'}))
        self.assertFalse(marker.exists())

    @unittest.skipUnless(sys.platform == 'linux', 'vfork-style spawning is Linux-only')
    def test_spawning_takes_no_copy_on_write_faults_in_the_helper(self):
        # #1030: a fork-style clone write-protects every page the helper owns,
        # so the helper faults again on each page it touches after every
        # spawn. A CLONE_VM | CLONE_VFORK child shares the address space and
        # the helper takes no such faults. Counting is exact, not a timing.
        def faults():
            stat = pathlib.Path(f'/proc/{self.process.pid}/stat').read_text()
            return int(stat.rsplit(')', 1)[1].split()[7])
        for sequence in range(1, 9):
            self.assertEqual(self.execute(sequence, ['/bin/true'])[0], 0)
        before = faults()
        for sequence in range(9, 9 + 64):
            self.assertEqual(self.execute(sequence, ['/bin/true'])[0], 0)
        self.assertLess(faults() - before, 16, 'the helper pays copy-on-write faults per spawn')

    def test_duplicate_sequence_is_refused_without_executing(self):
        self.execute(1, ['/bin/true'])
        marker = pathlib.Path(self.fixture.name) / 'must-not-run'
        self.connection.sendall(command(1, ['/bin/sh', '-c', f'touch {marker}']))
        self.assertEqual(self.connection.recv(1), b'')
        self.assertFalse(marker.exists())

    def test_oversized_frame_is_refused_before_allocation(self):
        self.connection.sendall(struct.pack('!I', 65537))
        self.assertEqual(self.connection.recv(1), b'')

    def test_privileged_helper_uid_is_refused(self):
        data = struct.pack('!QIIII', 1, 1, 0, self.helper_uid, 0) + text('/') + text('/bin/true')
        self.connection.sendall(struct.pack('!I', len(data)) + data)
        self.assertEqual(self.connection.recv(1), b'')

    def test_embedded_nul_is_refused_without_executing(self):
        self.connection.sendall(command(1, ['/bin/true\0ignored']))
        self.assertEqual(self.connection.recv(1), b'')

    def test_a_writer_paused_past_the_quiet_period_after_exit_gets_the_truncation_marker(self):
        # #715: under CPU contention a flooding descendant can go unscheduled
        # for longer than the helper's 10 ms quiet period after the command
        # exits. SIGSTOP makes that pause deterministic. The helper stops
        # reading while the descendant still holds the pipe, so whatever it
        # writes once resumed is lost, and the output must say so.
        code, output = self.execute(1, ['/bin/sh', '-c',
            'while :; do echo flood; done & writer=$!; sleep 0.1; kill -STOP $writer; '
            '(sleep 0.3; kill -CONT $writer) & exit 0'])
        self.assertEqual(code, 0)
        self.assertIn(b'flood', output[1])
        self.assertTrue(output[2].endswith(TRUNCATED), output[2][-80:])

    def test_closed_connection_during_output_reaches_cleanup_instead_of_sigpipe(self):
        self.connection.sendall(command(1, ['/bin/sh', '-c', 'while :; do echo flood; done']))
        self.assertEqual(exact(self.connection, 9), b"\x01" + struct.pack("!Q", 1))
        exact(self.connection, 9)  # the first output frame: the command is writing
        self.connection.close()
        self.process.wait(timeout=5)
        self.assertEqual(self.process.returncode, 125,
                         'the helper must clean up and exit, not die of SIGPIPE')


@unittest.skipUnless(sys.platform == 'linux', 'host child ownership requires Linux')
class NativeHostExecutorProtocol(ExecutorProtocol):
    helper_uid = 2100000000

    @classmethod
    def setUpClass(cls):
        cls.root = tempfile.TemporaryDirectory(prefix='rb-host-executor-protocol-')
        cls.binary = pathlib.Path(cls.root.name) / 'helper'
        subprocess.run(['cc', '-O2', '-std=c11', '-Wall', '-Wextra', '-Werror',
                        '-DRB_EXECUTOR_HOST', '-DRB_EXECUTOR_HOST_FIXTURE',
                        str(ROOT / 'src/bun/reusable_executor/helper.c'),
                        '-o', str(cls.binary)], check=True, capture_output=True)

    def test_detached_descendants_are_retired_before_the_slot_is_reused(self):
        import time
        marker = pathlib.Path(self.fixture.name) / 'escaped-command'
        code, _ = self.execute(1, ['/bin/sh', '-c',
            f'setsid /bin/sh -c "sleep 0.2; echo escaped > {marker}" & exit 0'])
        self.assertEqual(code, 0)
        self.assertEqual(self.execute(2, ['/bin/true'])[0], 0)
        time.sleep(0.35)
        self.assertFalse(marker.exists(), 'cleanup must retire children in new sessions too')
