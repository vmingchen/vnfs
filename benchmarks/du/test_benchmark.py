import importlib.util
import gzip
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock
import shutil
import subprocess
from types import SimpleNamespace

from compare import source_patch
from generate import generate, geometry, fingerprint

spec = importlib.util.spec_from_file_location('runner', Path(__file__).with_name('run.py'))
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


def row(src, sport, dport, kind, xid, programs='', procs='', ops=''):
    return '\t'.join(['1', src, sport, dport, kind, xid, programs, procs, ops, '']) + '\n'


class BenchmarkTests(unittest.TestCase):
    def test_source_patch_replays_tracked_non_crate_changes_byte_for_byte(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as scratch:
            root = Path(scratch)
            config = root / "Cargo.toml"
            original = b"[workspace]\r\nresolver = '2'\r\n"
            changed = b"[workspace]\r\nresolver = '3'\r\n"

            def git(*args, **kwargs):
                return subprocess.run(["git", "-C", str(root), *args], check=True, **kwargs)

            git("init", "-q")
            git("config", "core.autocrlf", "false")
            git("config", "color.diff", "always")
            git("config", "diff.noprefix", "true")
            config.write_bytes(original)
            git("add", config.name)
            git("-c", "user.name=Benchmark Test", "-c", "user.email=benchmark@example.invalid",
                "-c", "core.hooksPath=/dev/null", "commit", "-qm", "base")
            config.write_bytes(changed)
            patch = source_patch(root)
            config.write_bytes(original)
            git("apply", "-", input=patch)
            self.assertEqual(config.read_bytes(), changed)

    def test_failed_unmount_preserves_source_and_reports_the_primary_error(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as scratch:
            mount = Path(scratch) / "mount"
            mount.mkdir()
            source = mount / "source-file"
            source.write_text("must be preserved")
            failure = subprocess.CalledProcessError(1, ["umount", str(mount)])
            with mock.patch.object(runner.tempfile, 'mkdtemp', return_value=mount), \
                 mock.patch.object(runner.os, 'chdir'), \
                 mock.patch.object(runner, 'checked', side_effect=[None, failure]) as checked:
                with self.assertRaisesRegex(ValueError, "benchmark failed") as primary:
                    with runner.mounted_fixture("/fixture", "mock-mount-"):
                        raise ValueError("benchmark failed")
            self.assertEqual(source.read_text(), "must be preserved")
            self.assertIn(str(mount), primary.exception.__notes__[0])
            self.assertIn("umount", primary.exception.__notes__[0])
            self.assertEqual(checked.call_args_list[-1], mock.call(["umount", mount]))

    def test_capture_shutdown_failure_still_unmounts(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as scratch:
            mount = Path(scratch) / "mount"
            mount.mkdir()
            capture = mock.Mock()
            capture.wait.side_effect = RuntimeError("capture shutdown failed")
            with mock.patch.object(runner.tempfile, 'mkdtemp', return_value=mount), \
                 mock.patch.object(runner.os, 'chdir'), \
                 mock.patch.object(runner, 'checked') as checked:
                with self.assertRaisesRegex(RuntimeError, "capture shutdown failed"):
                    with runner.mounted_fixture("/fixture", "mock-mount-"):
                        with runner.cleaning_up(lambda: runner.stop_worker_processes(None, capture)):
                            pass
            self.assertFalse(mount.exists())
            self.assertEqual(checked.call_args_list[-1], mock.call(["umount", mount]))

    def test_timed_out_capture_is_killed_and_reaped(self):
        for fail_workload in (False, True):
            with self.subTest(fail_workload=fail_workload):
                capture = mock.Mock()
                timeout = subprocess.TimeoutExpired(["tcpdump"], 10)
                capture.wait.side_effect = [timeout, 0]
                primary = ValueError("benchmark failed")
                expected = type(primary) if fail_workload else type(timeout)
                with self.assertRaises(expected) as result:
                    with runner.cleaning_up(lambda: runner.stop_worker_processes(None, capture)):
                        if fail_workload:
                            raise primary
                if fail_workload:
                    self.assertIs(result.exception, primary)
                    self.assertIn(str(timeout), primary.__notes__[0])
                else:
                    self.assertIs(result.exception, timeout)
                self.assertEqual(capture.method_calls, [
                    mock.call.send_signal(runner.signal.SIGINT),
                    mock.call.wait(timeout=10),
                    mock.call.kill(),
                    mock.call.wait(),
                ])

    def test_final_trial_changes_prevent_a_publishable_result(self):
        import compare

        for entry, field in [('frozen', 'fixture'), ('frozen', 'binary'), ('compare', 'binary')]:
            with self.subTest(entry=entry, changed=field), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                fixture = root / 'fixture'
                generate(fixture, 1, 0, 1, 1)
                checkout = root / 'candidate'
                checkout.mkdir()
                (checkout / 'Cargo.lock').write_text('candidate lock')
                frozen = root / 'frozen-du'
                frozen.write_bytes(b'frozen executable')
                candidate = checkout / 'du'
                candidate.write_bytes(b'candidate executable')
                frozen_hash = runner.sha(frozen)
                published = root / 'published.json'
                published.write_text(json.dumps({'provenance': {'binary_sha256': frozen_hash}}))
                args = SimpleNamespace(
                    pairs=3, captures=1, timeout=10, output=root / 'results',
                    checkout=root, export='/fixture', fixture=fixture,
                    frozen=root, candidate=checkout, library=root, baseline_results=published,
                )
                payload = b'4096\ttree/f000-metadata-small-file\n8192\ttree\n'
                trial_count = 0

                def trial(*command):
                    nonlocal trial_count
                    stem = Path(command[command.index('--output') + 1])
                    with gzip.open(str(stem) + '.stdout.gz', 'wb') as stream:
                        stream.write(payload)
                    row = dict(stdout_sorted_sha256='same', stdout_lines=2, elapsed_ns=1000000)
                    if '--capture' in command:
                        row['wire'] = {'rpc_calls': 1}
                    Path(str(stem) + '.json').write_text(json.dumps(row))
                    trial_count += 1
                    if trial_count == (30 if entry == 'compare' else 20):
                        if field == 'fixture':
                            (fixture / 'tree' / 'f000-metadata-small-file').write_bytes(b'changed')
                        else:
                            frozen.write_bytes(b'changed executable')

                engine = compare.run if entry == 'compare' else runner
                real_sha = runner.sha

                def digest(path):
                    return real_sha(path) if Path(path).is_relative_to(root) else 'host digest'

                link = mock.Mock()
                link.delay.return_value = {}
                link.client.side_effect = trial
                command = compare.main if entry == 'compare' else runner.main
                with mock.patch.object(engine, 'build', return_value=(
                    frozen, {'binary_sha256': frozen_hash},
                )), mock.patch.object(engine, 'sha', side_effect=digest), \
                     mock.patch.object(compare, 'build_candidate', return_value=(
                         candidate, {'binary_sha256': real_sha(candidate)},
                     )), mock.patch.object(engine, 'checked', return_value='fixture'), \
                     mock.patch.object(compare, 'source_patch', return_value=b'source'), \
                     mock.patch.object(engine, 'Link') as network, mock.patch('builtins.print'):
                    network.return_value.__enter__.return_value = link
                    with self.assertRaisesRegex(ValueError, f'{field}.*changed during measurement'):
                        command(args)
                report = json.loads((args.output / 'results.json').read_text())
                self.assertNotIn('output_parity', report)
                self.assertNotIn('summary', report)

    def test_comparison_reaches_every_trial_after_building_and_checks_parity(self):
        import compare
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            fixture = root/'fixture'
            generate(fixture, 1, 0, 1, 1)
            checkout = root/'candidate'
            checkout.mkdir()
            (checkout/'Cargo.lock').write_text('candidate lock')
            binary = checkout/'du'
            binary.write_bytes(b'candidate executable')
            frozen = root/'frozen-du'
            frozen.write_bytes(b'frozen executable')
            frozen_hash = runner.sha(frozen)
            published = root/'published.json'
            published.write_text(json.dumps({'provenance': {'binary_sha256': frozen_hash}}))
            args = SimpleNamespace(pairs=3, captures=1, output=root/'results', export='/fixture',
                frozen=root/'frozen', candidate=checkout, library=root/'library',
                fixture=fixture, baseline_results=published)
            payload = b'4096\ttree/f000-metadata-small-file\n8192\ttree\n'
            parity = hashlib.sha256(b'\n'.join(sorted(payload.splitlines()))+b'\n').hexdigest()
            commands = []
            def trial(*command):
                commands.append(command)
                stem = Path(command[command.index('--output')+1])
                with gzip.open(str(stem)+'.stdout.gz', 'wb') as stream:
                    stream.write(payload)
                row = dict(stdout_sorted_sha256=parity, stdout_lines=2, elapsed_ns=1000000)
                if '--capture' in command:
                    row['wire'] = {'rpc_calls': 1}
                Path(str(stem)+'.json').write_text(json.dumps(row))
            link = mock.Mock()
            link.delay.return_value = {'ping_rtt_median_ms': 1.0}
            link.client.side_effect = trial
            with mock.patch.object(compare.run, 'build', return_value=(frozen,
                    {'binary_sha256': frozen_hash})), \
                 mock.patch.object(compare, 'build_candidate', return_value=(binary,
                    {'binary_sha256': runner.sha(binary)})), \
                 mock.patch.object(compare.run, 'checked', return_value='source'), \
                 mock.patch.object(compare, 'source_patch', return_value=b'source'), \
                 mock.patch.object(compare.run, 'Link') as network, \
                 mock.patch('builtins.print'):
                network.return_value.__enter__.return_value = link
                compare.main(args)
            result = json.loads((args.output/'results.json').read_text())
            self.assertTrue(result['output_parity'])
            self.assertTrue(result['post_order'])
            self.assertEqual(len(commands), 30)
            self.assertEqual(len(result['samples']), 30)
            self.assertEqual({s['variant'] for s in result['samples']},
                {'kernel', 'frozen-vfsi', 'candidate-vfsi'})
            self.assertEqual(sum(command[command.index('--binary')+1] == str(binary) for command in commands), 10)

    def test_shared_cargo_target_rejected_before_trials(self):
        import compare
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            published = root/'published.json'
            published.write_text(json.dumps({'provenance': {'binary_sha256': 'frozen'}}))
            args = SimpleNamespace(pairs=3, captures=1, output=root/'results',
                frozen=root/'frozen', candidate=root/'candidate', baseline_results=published)
            binary = root/'target/release/du'
            with mock.patch.object(compare.run, 'build', return_value=(binary, {'binary_sha256': 'frozen'})), \
                 mock.patch.object(compare, 'build_candidate', return_value=(binary, {'binary_sha256': 'candidate'})), \
                 self.assertRaisesRegex(ValueError, 'separate Cargo target directories'):
                compare.main(args)

    def test_candidate_is_rebuilt_before_source_provenance_is_recorded(self):
        import compare
        class SnapshotReached(Exception):
            pass
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            checkout = root / 'candidate'
            stale = checkout / 'target/release/du'
            stale.parent.mkdir(parents=True)
            stale.write_bytes(b'stale executable')
            # Cargo can choose another target directory; use its artifact path.
            rebuilt = root / 'custom-target/release/du'
            published = root / 'published.json'
            published.write_text(json.dumps({'provenance': {'binary_sha256': 'frozen'}}))
            args = SimpleNamespace(pairs=3, captures=1, output=root/'results',
                frozen=root/'frozen', candidate=checkout, library=root/'library',
                baseline_results=published)
            def build(command, **kwargs):
                self.assertEqual(command[:2], ['cargo', 'build'])
                for required in ['--release', '--locked', '--features', 'vnfs']:
                    self.assertIn(required, command)
                self.assertEqual(kwargs['cwd'], checkout.resolve())
                self.assertTrue(kwargs['check'])
                rebuilt.parent.mkdir(parents=True)
                rebuilt.write_bytes(b'rebuilt executable')
                kwargs['stdout'].write(json.dumps({'reason': 'compiler-artifact',
                    'target': {'name': 'du', 'kind': ['bin']}, 'executable': str(rebuilt)})+'\n')
            def snapshot(path):
                self.assertEqual(path, checkout)
                self.assertTrue(rebuilt.exists(), 'candidate must be rebuilt before snapshot')
                raise SnapshotReached
            with mock.patch.object(compare.run, 'build', return_value=(root/'frozen-du',
                    {'binary_sha256': 'frozen'})), \
                 mock.patch('subprocess.run', side_effect=build) as build_command, \
                 mock.patch.object(compare.run, 'checked', return_value='toolchain'), \
                 mock.patch.object(compare, 'source_patch', side_effect=snapshot), \
                 mock.patch.object(compare.run, 'sha', wraps=compare.run.sha) as digest:
                with self.assertRaises(SnapshotReached):
                    compare.main(args)
                self.assertEqual(build_command.call_count, 1)
                self.assertIn(mock.call(rebuilt), digest.call_args_list)

    def test_candidate_build_failure_stops_before_source_snapshot_or_measurement(self):
        import compare
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            checkout = root/'candidate'
            (checkout/'target/release').mkdir(parents=True)
            (checkout/'target/release/du').write_bytes(b'stale executable')
            (checkout/'Cargo.lock').write_text('lock')
            published = root/'published.json'
            published.write_text(json.dumps({'provenance': {'binary_sha256': 'frozen'}}))
            args = SimpleNamespace(pairs=3, captures=1, output=root/'results',
                frozen=root/'frozen', candidate=checkout, library=root/'library',
                fixture=root/'fixture', baseline_results=published)
            with mock.patch.object(compare.run, 'build', return_value=(root/'frozen-du',
                    {'binary_sha256': 'frozen'})), \
                 mock.patch('subprocess.run', side_effect=subprocess.CalledProcessError(101, ['cargo','build'])), \
                 mock.patch.object(compare, 'source_patch') as snapshot, \
                 mock.patch.object(compare.run, 'Link') as link:
                with self.assertRaises(subprocess.CalledProcessError):
                    compare.main(args)
                snapshot.assert_not_called()
                link.assert_not_called()

    def test_verify_checks_raw_output_against_report_and_sample(self):
        from report import verify

        with tempfile.TemporaryDirectory() as scratch:
            path = Path(scratch) / 'results.json'
            raw = path.parent / 'raw'
            raw.mkdir()
            data = b'one\ntwo\n'
            digest = hashlib.sha256(data).hexdigest()
            (raw / 'run.stdout.gz').write_bytes(gzip.compress(data))
            (raw / 'run.stderr.gz').write_bytes(gzip.compress(b''))
            sample = dict(method='kernel', regime='local', phase='timing', pair=0, raw='run')
            report = dict(output_parity=True, samples=[sample], stdout_sorted_sha256=digest,
                          fixture=dict(directories=1, regular_files=1))

            def check():
                path.write_text(json.dumps(report))
                return verify(path)

            self.assertEqual(check(), report)
            sample['stdout_sorted_sha256'] = report.pop('stdout_sorted_sha256')
            self.assertEqual(check(), report)
            report['stdout_sorted_sha256'] = digest
            for field, value in [('stdout_lines', 3), ('stdout_sorted_sha256', 'wrong')]:
                sample[field] = value
                with self.assertRaisesRegex(ValueError, 'raw output parity'):
                    check()
                del sample[field]
            for name in ['../raw/run', str(raw / 'run'), '', '..', None]:
                sample['raw'] = name
                with self.assertRaisesRegex(ValueError, 'invalid raw sample name'):
                    check()
            sample['raw'] = 'run'
            report['samples'].append(dict(sample, pair=1))
            with self.assertRaisesRegex(ValueError, 'duplicate raw sample'):
                check()
            report['samples'] = []
            with self.assertRaisesRegex(ValueError, 'no benchmark samples'):
                check()

    def test_comparison_tables_require_three_timings_and_a_capture_per_variant(self):
        from report import table
        variants = ['kernel', 'frozen-vfsi', 'candidate-vfsi']
        def report():
            samples = []
            for variant in variants:
                for pair in range(3):
                    samples.append(dict(regime='native', variant=variant, phase='timing',
                        pair=pair, elapsed_ns=1000000))
                samples.append(dict(regime='native', variant=variant, phase='capture',
                    pair=0, wire={'rpc_calls': 1}))
            return dict(candidate={}, regimes={'native': {}}, samples=samples)
        self.assertIn('1.000', table(report()))
        for value in [0, -1, True, None, float('nan'), float('inf')]:
            data = report()
            data['samples'][0]['elapsed_ns'] = value
            with self.assertRaisesRegex(ValueError, 'invalid timing sample'):
                table(data)
        for count in [-1, True, None, 1.5]:
            data = report()
            data['samples'][-1]['wire']['rpc_calls'] = count
            with self.assertRaisesRegex(ValueError, 'invalid RPC count'):
                table(data)
        data = report()
        data['samples'][-1]['pair'] = 1
        with self.assertRaisesRegex(ValueError, 'mismatched sample pairs'):
            table(data)
        for variant in variants:
            for count in [0, 1, 2]:
                with self.subTest(variant=variant, timings=count):
                    data = report()
                    data['samples'] = [s for s in data['samples'] if
                        s['variant'] != variant or s['phase'] != 'timing' or s['pair'] < count]
                    with self.assertRaisesRegex(ValueError, 'insufficient publishable samples'):
                        table(data)
            data = report()
            data['samples'] = [s for s in data['samples'] if
                s['variant'] != variant or s['phase'] != 'capture']
            with self.assertRaisesRegex(ValueError, 'insufficient publishable samples'):
                table(data)

    def _frozen_checkout(self, root, problem=None):
        baseline = json.loads((runner.HERE / 'baseline.json').read_text())
        checkout = root / 'frozen checkout'
        (checkout / 'target/release').mkdir(parents=True)
        (checkout / 'target/release/du').write_bytes(b'stale executable')
        shutil.copy(runner.HERE / 'Cargo.lock', checkout / 'Cargo.lock')
        if problem == 'lock':
            (checkout / 'Cargo.lock').write_text('changed lock')
        packages = [
            {'name': name, 'version': version, 'source': 'registry+https://example.invalid'}
            for name, version in baseline['packages'].items()
        ]
        if problem == 'version':
            packages[0]['version'] = '99.0.0'
        if problem == 'source':
            packages[0]['source'] = None
        if problem == 'missing':
            packages.pop()
        def checked(command, **kwargs):
            words = [str(word) for word in command]
            if 'rev-parse' in words:
                return 'wrong revision' if problem == 'revision' else baseline['port_revision']
            if 'diff' in words:
                return 'tracked edits' if problem == 'dirty' else ''
            if words[:2] == ['cargo', 'metadata']:
                return json.dumps({'packages': packages})
            if words[0] in ['rustc', 'cargo']:
                return 'test toolchain'
            raise AssertionError(words)
        return checkout, checked

    def test_frozen_build_uses_reported_executable_with_external_or_target_directories(self):
        for relative in [False, True]:
            with self.subTest(relative=relative), tempfile.TemporaryDirectory(dir='/tmp') as temp:
                root = Path(temp)
                checkout, checked = self._frozen_checkout(root)
                artifact = Path('custom/aarch64/release/du') if relative else root / 'external-cache/release/du'
                executable = (checkout / artifact).resolve()
                def build(command, **kwargs):
                    self.assertTrue(kwargs['check'])
                    self.assertEqual(Path(kwargs['cwd']).resolve(), checkout.resolve())
                    executable.parent.mkdir(parents=True)
                    executable.write_bytes(b'fresh executable')
                    kwargs['stdout'].write(json.dumps({
                        'reason': 'compiler-artifact', 'target': {'name': 'du', 'kind': ['bin']},
                        'executable': str(artifact),
                    }) + '\n')
                with mock.patch.object(runner, 'checked', side_effect=checked), \
                     mock.patch.object(runner.subprocess, 'run', side_effect=build):
                    binary, provenance = runner.build(str(checkout), root)
                self.assertEqual(binary, executable)
                self.assertEqual(provenance['binary_sha256'], runner.sha(executable))
                self.assertEqual((checkout / 'target/release/du').read_bytes(), b'stale executable')

    def test_frozen_build_rejects_missing_ambiguous_and_failed_artifacts(self):
        for outcome in ['missing', 'ambiguous', 'failed']:
            with self.subTest(outcome=outcome), tempfile.TemporaryDirectory(dir='/tmp') as temp:
                root = Path(temp)
                checkout, checked = self._frozen_checkout(root)
                def build(command, **kwargs):
                    if outcome == 'failed':
                        raise subprocess.CalledProcessError(1, command)
                    for executable in ([] if outcome == 'missing' else ['one/du', 'two/du']):
                        kwargs['stdout'].write(json.dumps({
                            'reason': 'compiler-artifact', 'target': {'name': 'du', 'kind': ['bin']},
                            'executable': executable,
                        }) + '\n')
                with mock.patch.object(runner, 'checked', side_effect=checked), \
                     mock.patch.object(runner.subprocess, 'run', side_effect=build):
                    with self.assertRaises(subprocess.CalledProcessError if outcome == 'failed' else RuntimeError):
                        runner.build(str(checkout), root)
                self.assertEqual((checkout / 'target/release/du').read_bytes(), b'stale executable')

    def test_frozen_build_preserves_source_lock_and_registry_version_gates(self):
        for problem in ['revision', 'dirty', 'lock', 'version', 'source', 'missing']:
            with self.subTest(problem=problem), tempfile.TemporaryDirectory(dir='/tmp') as temp:
                root = Path(temp)
                checkout, checked = self._frozen_checkout(root, problem)
                executable = root / 'du'
                executable.write_bytes(b'fresh executable')
                def build(command, **kwargs):
                    kwargs['stdout'].write(json.dumps({
                        'reason': 'compiler-artifact', 'target': {'name': 'du', 'kind': ['bin']},
                        'executable': str(executable),
                    }) + '\n')
                with mock.patch.object(runner, 'checked', side_effect=checked), \
                     mock.patch.object(runner.subprocess, 'run', side_effect=build) as built:
                    with self.assertRaises(ValueError):
                        runner.build(str(checkout), root)
                if problem in ['revision', 'dirty', 'lock']:
                    built.assert_not_called()

    def test_fingerprint_rejects_symlink_to_directory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            generate(root / "fixture", branches=1, depth=1, files=1, size=0)
            tree = root / "fixture/tree"
            (tree / "alias").symlink_to("d00", target_is_directory=True)
            with self.assertRaisesRegex(ValueError, "unexpected fixture object"):
                fingerprint(tree)

    def test_candidate_build_without_du_artifact_never_uses_cached_executable(self):
        from compare import build_candidate
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            checkout = root/'candidate'
            (checkout/'target/release').mkdir(parents=True)
            (checkout/'target/release/du').write_bytes(b'stale executable')
            def build(command, **kwargs):
                kwargs['stdout'].write(json.dumps({'reason': 'build-finished', 'success': True})+'\n')
            with mock.patch('subprocess.run', side_effect=build):
                with self.assertRaisesRegex(RuntimeError, 'exactly one du executable'):
                    build_candidate(checkout, root)

    def test_candidate_postorder_guard_rejects_parent_before_descendant(self):
        from compare import postorder
        with tempfile.TemporaryDirectory() as temp:
            stem = Path(temp) / 'trial'
            for data, valid in [
                (b'1\ttree/sub/file\n2\ttree/sub\n3\ttree\n', True),
                (b'3\ttree\n1\ttree/sub/file\n2\ttree/sub\n', False),
                (b'2\ttree/sub\n1\ttree/sub/file\n3\ttree\n', False),
            ]:
                with gzip.open(str(stem) + '.stdout.gz', 'wb') as out:
                    out.write(data)
                if valid:
                    postorder(stem)
                else:
                    with self.assertRaisesRegex(ValueError, 'directory precedes'):
                        postorder(stem)

    def test_geometry_and_mutation_detection(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp) / 'fixture'
            manifest = generate(root, 2, 2, 3, 128)
            self.assertEqual((manifest['directories'], manifest['regular_files']), (7, 21))
            self.assertEqual(manifest['logical_file_bytes'], 21 * 128)
            self.assertEqual(manifest['identity_sha256'], fingerprint(root / 'tree')['identity_sha256'])
            (root / 'tree/f000-metadata-small-file').write_bytes(b'changed')
            self.assertNotEqual(manifest['identity_sha256'], fingerprint(root / 'tree')['identity_sha256'])
            with self.assertRaises(FileExistsError):
                generate(root, 2, 2, 3, 128)

    def test_generator_bounds_before_creation(self):
        for arguments in [(0, 1, 1, 1), (16, 8, 128, 128), (1, 1, 1, -1)]:
            with self.assertRaises(ValueError):
                geometry(*arguments)

    def test_payload_boundaries(self):
        with tempfile.TemporaryDirectory() as temp:
            for size in [0, 1, 27, 128, 65536]:
                root = Path(temp) / str(size)
                manifest = generate(root, 1, 0, 1, size)
                self.assertEqual(manifest['logical_file_bytes'], size)

    def test_count_rpc_pdus_not_tcp_packets(self):
        lines = [row(runner.CLIENT, '4000', '2049', '0,0', '0x1,0x2', '100003,100003', '1,1', '53,22,26,53,22,9'),
                 row(runner.SERVER, '2049', '4000', '1,1', '0x1,0x2')]
        summary = runner.rpc_summary(lines)
        self.assertEqual(summary['rpc_calls'], 2)
        self.assertEqual(summary['procedures'], {'1': 2})
        self.assertEqual(summary['request_opcodes']['53'], 2)
        self.assertEqual(summary['unique_rpc_calls'], 2)

    def test_matching_empty_fields_do_not_establish_rpc_identity(self):
        for port, xid, procedure in [('', '1', '1'), ('4', '', '1'), ('4', '1', '')]:
            with self.subTest(port=port, xid=xid, procedure=procedure):
                call = row(runner.CLIENT, port, '2049', '0', xid, '100003', procedure)
                reply = row(runner.SERVER, '2049', port, '1', xid)
                with self.assertRaisesRegex(ValueError, 'missing RPC'):
                    runner.rpc_summary([call, reply])

    def test_unmatched_or_ambiguous_capture_rejected(self):
        for lines in [[], [row(runner.CLIENT, '4', '2049', '0', '1', '100003', '1')],
                      [row(runner.CLIENT, '4', '2049', '0,1', '1,2', '100003', '1')],
                      [row(runner.CLIENT, '4', '2049', '0,0', '1,2', '100003', '1,1')]]:
            with self.assertRaises(ValueError):
                runner.rpc_summary(lines)

    def test_retries_count_as_actual_calls(self):
        call = row(runner.CLIENT, '4', '2049', '0', '1', '100003', '1')
        reply = row(runner.SERVER, '2049', '4', '1', '1')
        summary = runner.rpc_summary([call, reply, call, reply])
        self.assertEqual(summary['rpc_calls'], 2)
        self.assertEqual(summary['unique_rpc_calls'], 1)
        self.assertEqual(summary['repeated_xids'], 1)

    def test_lock_and_release_frozen_together(self):
        baseline = json.loads(Path(__file__).with_name('baseline.json').read_text())
        self.assertEqual(runner.sha(Path(__file__).with_name('Cargo.lock')), baseline['cargo_lock_sha256'])
        self.assertEqual(baseline['packages']['vnfs'], '0.0.27')

    @unittest.skipUnless(shutil.which('tshark'), 'offline dissector integration requires tshark')
    def test_reserved_client_port_decoded_as_rpc(self):
        with tempfile.TemporaryDirectory() as temp:
            capture = Path(temp) / 'case.pcap'
            fixture = Path(__file__).parent / 'fixtures/rpc-source-port-705.pcap.gz'
            capture.write_bytes(gzip.decompress(fixture.read_bytes()))
            summary = runner.capture_summary(capture, Path(temp) / 'case')
            self.assertEqual(summary['rpc_calls'], 1)
            self.assertEqual(summary['procedures'], {'1': 1})
            rows = gzip.decompress((Path(temp) / 'case.rpc-fields.tsv.gz').read_bytes()).decode().splitlines()
            self.assertEqual(rows[1].split('\t')[2], '705')

    def test_cleanup_only_deletes_resources_it_created(self):
        for fail_on in [('ip', 'link', 'add'), ('ip', 'link', 'set')]:
            link, calls = runner.Link(), []
            def command(*args):
                calls.append(args)
                if args[:3] == fail_on:
                    raise RuntimeError('injected setup failure')
                return '[]' if args[:2] == ('ip', '-j') else ''
            with mock.patch.object(link, 'privileged', side_effect=command):
                with self.assertRaisesRegex(RuntimeError, 'injected'):
                    link.__enter__()
            self.assertIn(('ip', 'netns', 'del', link.ns), calls)
            self.assertEqual(('ip', 'link', 'del', link.host) in calls,
                             fail_on == ('ip', 'link', 'set'))


if __name__ == '__main__':
    unittest.main()
