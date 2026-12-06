#!/usr/bin/env python3
"""NW-1028: synthetic launchd/MCP witness; only touches a unique fixture."""
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import time
import uuid

assert sys.platform == 'darwin', 'requires a macOS GUI launchd domain'
binpath = Path(sys.argv[1]).resolve(strict=True)
evidence = Path(os.environ['RUNNER_TEMP']) / 'witness' / 'vault-policy'
evidence.mkdir(parents=True, exist_ok=True)
root = Path.home() / 'Library/Caches' / ('io.kehl.nestweaver-witness-' + uuid.uuid4().hex)
root.mkdir(mode=0o700)
vault, db, config = root / 'vault', root / 'brain.lbug', root / 'instance.toml'
instance = hashlib.sha256(str(db.resolve()).encode()).hexdigest()[:8]
daemon_label = 'io.kehl.nestweaver.' + instance
watch_label = 'io.kehl.nestweaver.witness.' + uuid.uuid4().hex
watch_plist = root / 'watch.plist'
daemon_plist = Path.home() / 'Library/LaunchAgents' / (daemon_label + '.plist')
domain = 'gui/' + str(os.getuid())
log = (evidence / 'events.jsonl').open('w')
program = None

def record(**entry):
    entry['time'] = time.time()
    log.write(json.dumps(entry, default=str) + '\n'); log.flush()

def run(args, check=True, timeout=120):
    p = subprocess.run(list(map(str,args)), capture_output=True, text=True, timeout=timeout)
    record(command=list(map(str,args)), code=p.returncode, stdout=p.stdout, stderr=p.stderr)
    if check and p.returncode: raise RuntimeError('command failed: ' + str(args))
    return p

def service(label):
    return run(['launchctl','print',domain+'/'+label], check=False, timeout=15)

def pid(label):
    p = service(label)
    m = re.search(r'\bpid = (\d+)', p.stdout)
    return int(m.group(1)) if p.returncode == 0 and m else None

def call(name, args, deadline=None):
    timeout = 30
    if deadline is not None:
        timeout = min(timeout, deadline - time.monotonic())
        if timeout <= 0:
            raise RuntimeError('phase deadline expired')
    frames = [
      {'jsonrpc':'2.0','id':1,'method':'initialize','params':{'protocolVersion':'2024-11-05','capabilities':{},'clientInfo':{'name':'nw1028','version':'1'}}},
      {'jsonrpc':'2.0','method':'notifications/initialized'},
      {'jsonrpc':'2.0','id':2,'method':'tools/call','params':{'name':name,'arguments':args}}]
    p = subprocess.run([str(binpath),'mcp','--db',str(db),'--config',str(config)], input=''.join(json.dumps(x)+'\n' for x in frames), capture_output=True, text=True, timeout=timeout)
    record(tool=name, arguments=args, code=p.returncode, stdout=p.stdout, stderr=p.stderr)
    if p.returncode: raise RuntimeError('MCP exited nonzero')
    reply = next(json.loads(line) for line in p.stdout.splitlines() if json.loads(line).get('id') == 2)
    result = reply.get('result', {})
    if 'error' in reply or result.get('isError'): raise RuntimeError(json.dumps(reply))
    return result.get('structuredContent', {})

def poll(phase, expected, daemon_pid, watcher_pid, keep_uid=None, drop_uid=None):
    deadline = time.monotonic()+120
    while time.monotonic() < deadline:
        sampled_at = time.monotonic()
        try:
            context = call('brain_context', {'seeds':['Keep000']}, deadline)
            status = call('brain_status', {}, deadline)
            search = call('brain_search', {'query':'Drop000', 'no_cache':True}, deadline)
            regex = call('regex_search', {'pattern':'dropmarkerxyz000', 'no_cache':True}, deadline)
            backlinks = call('backlinks', {'uid': keep_uid, 'limit':1000}, deadline) if keep_uid else None
            count = status.get('notes')
            current = status.get('index_compatibility',{}).get('vault_refresh_required') == []
            search_rows = search.get('results')
            regex_rows = regex.get('results')
            assert isinstance(search_rows, list) and isinstance(regex_rows, list)
            search_present = any(r.get('uid') == drop_uid for r in search_rows) if drop_uid else any(r.get('title') == 'Drop000' for r in search_rows)
            regex_present = any(r.get('matched') == 'dropmarkerxyz000' and r.get('title') == 'Drop000' for r in regex_rows)
            links_present = any(r.get('source_note_uid') == drop_uid for r in backlinks.get('backlinks', [])) if backlinks else regex_present
            if count == expected and current and search_present == (expected == 200) and regex_present == (expected == 200) and links_present == (expected == 200):
                assert pid(daemon_label) == daemon_pid and pid(watch_label) == watcher_pid
                record(phase=phase, converged=True, count=count, context=context)
                return
        except (RuntimeError, StopIteration, ValueError, subprocess.TimeoutExpired) as e:
            record(phase=phase, sample_error=str(e))
        time.sleep(max(0, min(sampled_at + 5, deadline) - time.monotonic()))
    raise RuntimeError(phase + ' did not converge within 120 seconds')

try:
    assert not daemon_plist.exists() and service(daemon_label).returncode != 0
    assert service(watch_label).returncode != 0
    for group in ('keep','drop'):
        (vault/group).mkdir(parents=True)
        for i in range(100):
            title = group.capitalize()+f'{i:03}'
            text = f'# {title}\n' + (f'dropmarkerxyz{i:03}\n' + ('[[Keep000]]\n' if i == 0 else '') if group == 'drop' else 'keepmarkerxyz\n')
            (vault/group/(title+'.md')).write_text(text)
    config.write_text(
        'instance_id = "default"\n'
        '[snapshot_storage]\nbackend = "local"\npath = ' + json.dumps(str(root / 'snapshots')) + '\n'
        '[workspace]\nbackend = "local"\npath = ' + json.dumps(str(root / 'workspace')) + '\n'
        '[inference]\nendpoint = "http://127.0.0.1:1"\nembedding_model = "unused"\nsummary_model = "unused"\n'
        '[git]\ncredential_method = "gh"\n'
        '[embedding]\nauto_repair_cache = false\ncache_dir = ' + json.dumps(str(root / 'models')) + '\n'
        '[[repos]]\ntype = "vault"\nurl = ' + json.dumps(vault.as_uri()) + '\n'
    )
    run([binpath,'brain','add',vault,'--name','nw1028','--db',db,'--config',config])
    daemon_pid = None
    for _ in range(30):
        daemon_pid = pid(daemon_label)
        if daemon_pid: break
        time.sleep(1)
    assert daemon_pid, 'fixture daemon must be launchd-owned'
    program = [str(binpath),'brain','watch',str(vault),'--name','nw1028','--db',str(db),'--config',str(config)]
    with watch_plist.open('wb') as f:
        plistlib.dump({'Label':watch_label,'ProgramArguments':program,'RunAtLoad':True,'KeepAlive':True,'StandardOutPath':str(evidence/'watch.stdout'),'StandardErrorPath':str(evidence/'watch.stderr')},f)
    run(['launchctl','bootstrap',domain,watch_plist])
    for _ in range(30):
        watcher_pid = pid(watch_label)
        if watcher_pid: break
        time.sleep(1)
    assert watcher_pid, 'fixture watcher did not start'
    poll('initial',200,daemon_pid,watcher_pid)
    keep_uid = call('note_get', {'title':'Keep000'})['uid']
    drop_uid = call('note_get', {'title':'Drop000'})['uid']
    poll('initial-backlink',200,daemon_pid,watcher_pid,keep_uid,drop_uid)
    (vault/'.brainignore').write_text('drop/**\n')
    poll('exclude',100,daemon_pid,watcher_pid,keep_uid,drop_uid)
    with (vault/'drop/Drop000.md').open('a') as f: f.write('\nstalewatchermarkerxyz\n')
    time.sleep(10)
    poll('stays-excluded',100,daemon_pid,watcher_pid,keep_uid,drop_uid)
    assert not any(r.get('matched') == 'stalewatchermarkerxyz' for r in call('regex_search', {'pattern':'stalewatchermarkerxyz','no_cache':True})['results'])
    (vault/'.brainignore').unlink()
    poll('reinclude',200,daemon_pid,watcher_pid,keep_uid,drop_uid)
    assert any(r.get('matched') == 'stalewatchermarkerxyz' and r.get('title') == 'Drop000' for r in call('regex_search', {'pattern':'stalewatchermarkerxyz','no_cache':True})['results'])
    record(result='PASS')
finally:
    # Never unload a label unless this exact plist still describes our fixture.
    if program is not None and watch_plist.exists():
        with watch_plist.open('rb') as f: watch = plistlib.load(f)
        if watch.get('Label') == watch_label and watch.get('ProgramArguments') == program:
            run(['launchctl','bootout',domain,watch_plist], check=False, timeout=15)
    # The generated daemon plist must name both our binary and exact DB before stop.
    if daemon_plist.exists():
        with daemon_plist.open('rb') as f: daemon = plistlib.load(f)
        args = daemon.get('ProgramArguments', [])
        if daemon.get('Label') == daemon_label and str(binpath) in args and str(db) in args:
            run([binpath,'daemon','--db',db,'stop'], check=False, timeout=30)
        else:
            record(cleanup_refused='daemon plist identity mismatch')
    log.close()
