"""Public diagnostics for fleet preparation. Ansible results and command payloads can contain credentials."""
import json
import re

GUESTS = r'localhost|nested-(?:gateway|app-dev|app-prod)'
RECAP = re.compile(rf'^({GUESTS})\s*:\s*((?:[a-z]+=\d+\s*)+)$')
TASK = re.compile(r'^(TASK|RUNNING HANDLER) \[(.+)\] \*+$')
HOST_ERROR = re.compile(rf'^(?:fatal|failed): \[({GUESTS})\](?:: (FAILED|UNREACHABLE)!| \(item=.*\) =>)')
HOST_RESULT = re.compile(rf'^(ok|changed|skipping): \[({GUESTS})\]')
ERROR_START = re.compile(r'^(?:\[ERROR\]:|ERROR!|Error:|fatal:|error:)', re.IGNORECASE)
TASK_NAME = re.compile(r'^\s*-\s+name:\s+([^{}\r\n]+)$', re.MULTILINE)
LOG_LIMIT = 64 * 1024
ANSI = re.compile(r'\x1b\[[0-9;]*m')
# Copy only these fixed phrases, never the surrounding text, arguments, or module result.
CAUSES = (
    'database is locked', 'permission denied', 'operation not permitted', 'no space left on device',
    'read-only file system', 'connection refused', 'connection reset by peer', 'broken pipe',
    'connection timed out', 'context deadline exceeded', 'i/o timeout', 'timed out',
    'temporary failure in name resolution', 'no route to host', 'network is unreachable',
    'no such file or directory', 'failed to connect to the bus', 'could not acquire lock',
    'resource temporarily unavailable', 'checksum mismatch', 'failed to download',
    'non-zero return code', 'module result deserialization failed', 'failed to execute',
    'a worker was found in a dead state', 'the instance is not running', 'no hosts matched',
    'missing required collection', 'could not resolve module/action', 'failed to parse',
    'job for orbit-agent.service canceled', 'timeout when waiting for',
)


def lines(output):
    # TimeoutExpired uses bytes even when subprocess.run requested text.
    if isinstance(output, bytes):
        output = output.decode(errors='replace')
    return ANSI.sub('', output or '').splitlines()


def causes(text):
    lower = text.lower()
    return [phrase for phrase in CAUSES if phrase in lower]


def command_tail(stdout, stderr):
    """Keep useful, fixed system error phrases from the tail of each stream."""
    tail = '\n'.join(line for stream in (stderr, stdout) for line in lines(stream)[-12:])
    return ', '.join(causes(tail))


def ansible_output(stdout, stderr, ansible_dir, *, full=False):
    """Keep the first failures, last task/hosts, and every recap row. Drop arbitrary result text."""
    # Task labels are safe only if they are static labels from the checked-out plays, rather than rendered variables.
    task_names = {name.strip().strip("'\"") for path in (*ansible_dir.glob('proof-*.yml'), *(ansible_dir / 'tasks').glob('*.yml'))
                  for name in TASK_NAME.findall(path.read_text(encoding='utf-8'))}
    task = None
    results, errors, recap, trace = [], [], [], []
    failure = None
    for line in [*lines(stdout), *lines(stderr)]:
        if match := RECAP.fullmatch(line):
            recap.append(f'{match[1]} : {match[2].strip()}')
        if match := TASK.fullmatch(line):
            task = f'{match[1]} [{match[2][:180]}]' if match[2] in task_names else 'Ansible task'
            trace.append(task)
            results = []
            failure = None
        if match := HOST_RESULT.match(line):
            result = f'{match[1]}: [{match[2]}]'
            results.append(result)
            trace.append(result)
        if match := HOST_ERROR.match(line):
            host_error = f'{match[2] or "FAILED"} [{match[1]}]'
            failure = [f'{task}: {host_error}' if task else host_error]
            errors.append(failure)
        elif ERROR_START.match(line):
            failure = ['Ansible error']
            errors.append(failure)
        if failure is not None:
            failure.extend(cause for cause in causes(line) if cause not in failure)
            if match := re.match(r'^\s+rc:\s*(-?\d+)\s*$', line):
                failure.append(f'task exit {match[1]}')
    details = trace if full else []
    details.extend(', '.join(error[:5]) for error in errors[:5])
    if task and not full:
        details.append('Last task: ' + ', '.join([task, *list(dict.fromkeys(results))[:5]]))
    if recap:
        details.extend(['PLAY RECAP', *dict.fromkeys(recap)])
    return '\n'.join(details)


def records(stderr):
    """Read only the child runner's diagnostic records, leaving ordinary stderr private."""
    for line in lines(stderr):
        if line.startswith('orbit-proof: '):
            try:
                event = json.loads(line.removeprefix('orbit-proof: '))
            except ValueError:
                continue
            if isinstance(event, dict):
                yield {key: value for key, value in event.items()
                       if key in ('step', 'output', 'failure', 'unexpected', 'base_miss') and isinstance(value, str)}


def events(stderr):
    found = {}
    for record in records(stderr):
        found.update(record)
    return found


def write_log(path, stderr, outcome):
    labels = {'step': 'Start', 'output': 'Output', 'failure': 'Failure', 'unexpected': 'Exception', 'base_miss': 'Proof-ready base missed'}
    messages = [f'{labels[key]}: {value}' for record in records(stderr) for key, value in record.items()]
    body = ('\n'.join([*messages, outcome]) + '\n').encode()
    if len(body) > LOG_LIMIT:
        marker = b'[earlier setup output omitted]\n'
        tail = body[-(LOG_LIMIT - len(marker)):]
        body = marker + tail.partition(b'\n')[2]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(body)
