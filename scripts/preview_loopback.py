"""Exercise the preview against the local, redacted 285-frame SM-02 archive only."""
import argparse
from collections import Counter
import json
from pathlib import Path
import select
import socket
import subprocess
from time import perf_counter

from replay_native_panel import read_panel, same_policy
from summarize_turn_panel import quantiles


def send(sock, data):
    sock.sendall((json.dumps(data, separators=(',', ':')) + '\n').encode())


def check(ok, message):
    if not ok:
        raise ValueError(message)


def sample(args, mode, paths, references):
    counts = Counter()
    latency, extra = [], []
    log = args.output / f'{mode}.jsonl'
    with socket.socket() as listener, log.open('wb') as stdout, (
        args.output / f'{mode}-plans.jsonl').open('w', encoding='utf-8') as plans:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(10)
        cmd = [str(args.exe.resolve()), 'live', '--native-current', '--release-info',
               str(args.release_info), '--port', str(listener.getsockname()[1]), '--json']
        if mode in ('lethal', 'both'):
            cmd.append('--hud-lethal')
        if mode not in ('off', 'lethal'):
            cmd.append('--hud-plan')
        proc = subprocess.Popen(cmd, stdout=stdout,
                                creationflags=getattr(subprocess, 'CREATE_NO_WINDOW', 0))
        try:
            sock, _ = listener.accept()
            with sock, sock.makefile('rb', buffering=0) as stream:
                sock.settimeout(5)
                for i, path in enumerate(paths, 1):
                    raw = json.loads(path.read_bytes())
                    pos = dict(state_id=i, request_id=f'a{i}')
                    raw.update(**pos, capabilities=dict(
                        spiremind_native_current=1, spiremind_power_visibility=1,
                        spiremind_lease=1, spiremind_hud=1, spiremind_plan=int(mode != 'old')))
                    send(sock, raw)
                    ack = json.loads(stream.readline())
                    check(ack['action'] == 'advice' and set(ack['advice']) == {'hand_back'}, 'ack')
                    if i == 1:
                        check(not select.select([sock], [], [], .12)[0], 'before confirmation')
                    send(sock, dict(**pos, type='spiremind_confirm', lease_seq=1))
                    advice = json.loads(stream.readline())
                    start = perf_counter()
                    check(advice['action'] == 'spiremind_hud' and advice['state_id'] == i and
                          advice['status'] in ('ok', 'forced', 'blocked'), 'baseline must lead')
                    latency.append(advice['receive_to_result_ms'])
                    counts[advice.get('reason') or advice['status']] += 1
                    if select.select([sock], [], [], .19 if mode in ('on','lethal','both') else .01)[0]:
                        p = json.loads(stream.readline())
                        extra.append(1000 * (perf_counter()-start))
                        check(p['action'] == 'spiremind_hud' and p['status'] == 'plan' and
                              p['request_id'] == pos['request_id'] and p['state_id'] == i and
                              mode in ('on', 'lethal', 'both') and advice['status'] in ('ok', 'forced'), 'unexpected plan')
                        if p['plan'].get('lethal'):
                            check(mode in ('lethal', 'both') and p['plan']['boundary'] == 'victory' and
                                  p['plan']['enemy_hp'] == 0 and p['plan']['hp'] > 0, 'invalid lethal')
                            counts['proof'] += 1
                        else:
                            check(mode != 'lethal', 'unexpected partial plan')
                        counts[p['plan']['boundary']] += 1
                        counts['multi'] += len(p['plan']['steps']) >= 2
                        plans.write(json.dumps(p) + '\n')
                    send(sock, dict(**pos, type='spiremind_withdraw'))
                    clear = json.loads(stream.readline())
                    check(clear['status'] == 'clear' and clear['state_id'] == i, 'late packet')
        finally:
            proc.terminate()
            proc.wait(timeout=10)
    events = [json.loads(line) for line in log.read_bytes().splitlines()]
    results = [e for e in events if e['status'] in ('ok', 'forced', 'blocked')]
    check(len(results) == len(paths), 'missing results')
    for ref, result in zip(references, results):
        if result['status'] != 'blocked':
            check(same_policy(ref, result), 'baseline differs from archive')
    print(mode, counts, 'baseline_ms', quantiles(latency, [50, 95, 99, 100]),
          'extra_ms', quantiles(extra, [50, 95, 99, 100]))
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('exe', 'release_info', 'archive', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--lethal', action='store_true')
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    panel, paths, _ = read_panel(args.archive/'act3-review-events.jsonl',
                                 args.archive/'captures', Counter(ok=273, forced=12), set())
    if args.lethal:
        off = sample(args, 'off', paths, panel.values())
        for mode in ('lethal', 'both'):
            enabled = sample(args, mode, paths, panel.values())
            for a, b in zip(off, enabled, strict=True):
                check(a['status'] == b['status'] and same_policy(a, b), 'changed baseline')
        return
    off = sample(args, 'off', paths[:12], panel.values())
    old = sample(args, 'old', paths[:12], panel.values())
    on = sample(args, 'on', paths, panel.values())
    for a, b, c in zip(off, old, on[:12], strict=True):
        check(a['status'] == b['status'] == c['status'] and same_policy(a, b)
              and same_policy(b, c), 'opt-in changed baseline')


if __name__ == '__main__':
    main()
