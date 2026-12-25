#!/usr/bin/env python3
"""Verify retained raw evidence and regenerate the concise results table."""
import argparse
import gzip
import hashlib
import json
from pathlib import Path
import re
import statistics

from run import rpc_summary


def verify(path):
    report = json.loads(path.read_text())
    if report.get('output_parity') is not True:
        raise ValueError('experiment did not complete')
    if not report['samples']:
        raise ValueError('no benchmark samples')
    expected = report.get('stdout_sorted_sha256')
    if expected is None:
        expected = report['samples'][0].get('stdout_sorted_sha256')
    count = report['fixture']['directories'] + report['fixture']['regular_files']
    raw, keys, stems = path.parent / 'raw', set(), set()
    for sample in report['samples']:
        method = sample.get('variant', sample.get('method'))
        key = tuple(sample[k] for k in ('regime', 'phase', 'pair')) + (method,)
        if key in keys:
            raise ValueError('duplicate sample')
        keys.add(key)
        name = sample['raw']
        if not isinstance(name, str) or not name or name == '..' or Path(name).name != name:
            raise ValueError('invalid raw sample name')
        stem = raw / name
        if stem in stems:
            raise ValueError('duplicate raw sample')
        stems.add(stem)
        data = gzip.decompress(Path(str(stem) + '.stdout.gz').read_bytes())
        lines = data.splitlines()
        digest = hashlib.sha256(b'\n'.join(sorted(lines)) + b'\n').hexdigest()
        if (digest != expected or len(lines) != count
                or sample.get('stdout_sorted_sha256', digest) != digest
                or sample.get('stdout_lines', count) != count):
            raise ValueError('raw output parity failed')
        stderr = gzip.decompress(Path(str(stem) + '.stderr.gz').read_bytes()).decode()
        if method != 'kernel' and not re.search(r'\[vnfs\] rpc_calls=[1-9][0-9]*', stderr):
            raise ValueError('VFSI path not demonstrated')
        if 'candidate' in report:
            from compare import postorder
            postorder(stem)
        if sample['phase'] == 'capture':
            log = Path(str(stem) + '.capture.log').read_text()
            drops = re.search(r'(\d+) packets dropped by kernel', log)
            if not drops or int(drops[1]):
                raise ValueError('invalid capture drop count')
            with gzip.open(str(stem) + '.rpc-fields.tsv.gz', 'rt') as stream:
                next(stream)
                counters = rpc_summary(stream)
            if any(counters[k] != sample['wire'][k] for k in counters):
                raise ValueError('raw RPC counts differ from summary')
            with gzip.open(str(stem) + '.pcap.gz', 'rb') as stream:
                if hashlib.file_digest(stream, 'sha256').hexdigest() != sample['wire']['pcap_sha256']:
                    raise ValueError('pcap digest differs')
    if 'candidate' in report:
        for filename, field in [('candidate-port.patch', 'port_patch_sha256'),
                                ('candidate-library.patch', 'library_patch_sha256'),
                                ('candidate-Cargo.lock', 'lock_sha256')]:
            if hashlib.sha256((path.parent/filename).read_bytes()).hexdigest() != report['candidate'][field]:
                raise ValueError('candidate provenance differs: '+filename)
    return report


def paired_medians(report, regime, field, variants):
    values = []
    pairs = None
    for variant in variants:
        samples = [s for s in report['samples'] if s['regime'] == regime and s[field] == variant]
        timings = [s.get('elapsed_ns') for s in samples if s['phase'] == 'timing']
        if any(type(ns) is not int or ns <= 0 for ns in timings):
            raise ValueError('invalid timing sample')
        counts = [s['wire']['rpc_calls'] for s in samples if s['phase'] == 'capture']
        if any(type(n) is not int or n < 0 for n in counts):
            raise ValueError('invalid RPC count')
        if len(timings) < 3 or not counts:
            raise ValueError('insufficient publishable samples')
        current = {(s['phase'], s['pair']) for s in samples}
        if len(current) != len(samples) or (pairs is not None and current != pairs):
            raise ValueError('mismatched sample pairs')
        pairs = current
        values.append((statistics.median(timings) / 1e6, statistics.median(counts)))
    return values


def table(report):
    if 'candidate' in report:
        rows = ['| Network | Kernel, ms | Frozen VFSI, ms | Candidate, ms | vs kernel | vs frozen VFSI | RPCs: kernel / frozen / candidate |',
                '|---|---:|---:|---:|---:|---:|---|']
        for regime in report['regimes']:
            kernel, frozen, candidate = paired_medians(
                report, regime, 'variant', ('kernel', 'frozen-vfsi', 'candidate-vfsi'))
            rows.append(f'| {regime} | {kernel[0]:.3f} | {frozen[0]:.3f} | {candidate[0]:.3f} | '
                        f'{kernel[0]/candidate[0]:.2f}× | {frozen[0]/candidate[0]:.2f}× | '
                        f'{kernel[1]:,.0f} / {frozen[1]:,.0f} / {candidate[1]:,.0f} |')
        return '\n'.join(rows)
    rows = ['| Network | Measured RTT, ms | Kernel median, ms | VFSI median, ms | Speedup | Kernel RPCs | VFSI RPCs | Parity |',
            '|---|---:|---:|---:|---:|---:|---:|---|']
    for regime, network in report['regimes'].items():
        kernel, vfsi = paired_medians(report, regime, 'method', ('kernel', 'vfsi'))
        rows.append(f'| {regime} | {network["ping_rtt_median_ms"]:.3f} | {kernel[0]:.3f} | {vfsi[0]:.3f} | '
                    f'{kernel[0]/vfsi[0]:.2f}× | {kernel[1]:,.0f} | {vfsi[1]:,.0f} | Identical |')
    return '\n'.join(rows)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('results', type=Path)
    args = parser.parse_args()
    print(table(verify(args.results)))
