"""One request to the nested Gateway's public HTTP API or MCP endpoint, as the proof runner's operator, and the Operation it started.

Test support of the proof runner (swamp/proof/runner/steps.py `api` and `mcp`), never a production path. It reads one JSON document on stdin:

    {"url": "https://10.45.0.1", "ca": "<file>", "method": "POST", "path": "/api/v1/...", "body": {...} | null,
     "headers": {"Idempotency-Key": "..."}, "follow": "data.id" | null, "seconds": 150}

A named caller can pass the pinned PEM as `ca_pem` instead of a file path.

It sends the request with curl (the operator's identity is the address the request comes from), and prints one JSON document:

    {"status": 202, "request_id": "...", "body": {...} | null, "text": "<body when not JSON>", "secs": 0.12,
     "operation": {...} | null, "operation_error": "<why the Operation could not be followed>" | null}

With `follow`, the value at that dotted path of the reply (or of the MCP tool's reply, `body.result.content[0].text` read as JSON) names an
Operation: it is read with GET /api/v1/operations/{id} every second until its status is succeeded, failed or cancelled, or `seconds`
pass. The MCP endpoint may answer as an event stream: the last `data:` line is the JSON-RPC reply.
"""
import json
import subprocess
import sys
import tempfile
import time

TERMINAL = ('succeeded', 'failed', 'cancelled')


def curl(url, ca, method, path, body=None, headers=None, timeout=60):
    marker = '\n--proof-status--'
    argv = ['curl', '--silent', '--show-error', '--noproxy', '*', '--max-time', str(timeout), '--cacert', ca, '-X', method,
            '-H', 'Accept: application/json, text/event-stream', '-D', '/dev/stderr', '-w', marker + '%{http_code}', url + path]
    for name, value in (headers or {}).items():
        argv += ['-H', f'{name}: {value}']
    if body is not None:
        argv += ['-H', 'Content-Type: application/json', '--data-binary', '@-']
    started = time.monotonic()
    done = subprocess.run(argv, input=None if body is None else json.dumps(body), capture_output=True, text=True, timeout=timeout + 5)
    secs = round(time.monotonic() - started, 3)
    if done.returncode != 0 or marker not in done.stdout:
        raise RuntimeError(f'curl {method} {path}: exit {done.returncode}: {done.stderr.strip()[-300:]}')
    text, _, status = done.stdout.rpartition(marker)
    request_id = None
    for line in done.stderr.splitlines():
        name, _, value = line.partition(':')
        if name.strip().lower() == 'x-orbit-request-id':
            request_id = value.strip()
    return int(status), request_id, text, secs


def parse(text):
    """The JSON of a reply: a plain document, or the last `data:` line of an event stream."""
    try:
        return json.loads(text)
    except ValueError:
        pass
    data = [line[5:].strip() for line in text.splitlines() if line.startswith('data:')]
    try:
        return json.loads(data[-1]) if data else None
    except ValueError:
        return None


def at(document, path):
    value = document
    for part in path.split('.'):
        if isinstance(value, list) and part.isdigit() and int(part) < len(value):
            value = value[int(part)]
        elif isinstance(value, dict) and part in value:
            value = value[part]
        else:
            return None
    return value


def tool_reply(document):
    """The API document an MCP tools/call answered with, read from its first text content."""
    text = at(document, 'result.content.0.text')
    if not isinstance(text, str):
        return None
    try:
        return json.loads(text)
    except ValueError:
        return None


def follow(request, operation):
    deadline = time.monotonic() + int(request.get('seconds') or 150)
    last = None
    while True:
        status, _, text, _ = curl(request['url'], request['ca'], 'GET', f'/api/v1/operations/{operation}')
        document = parse(text)
        if status != 200 or not isinstance(document, dict) or not isinstance(document.get('data'), dict):
            return None, f'operation-show {operation}: HTTP {status}'
        last = document['data']
        if last.get('status') in TERMINAL:
            return last, None
        if time.monotonic() > deadline:
            return last, f'operation {operation} still {last.get("status")} after {request.get("seconds") or 150} s'
        time.sleep(1)


def request_api(request):
    status, request_id, text, secs = curl(request['url'], request['ca'], request['method'], request['path'], request.get('body'),
                                          request.get('headers'))
    body = parse(text)
    answer = {'status': status, 'request_id': request_id, 'body': body, 'text': None if body is not None else text[-2000:], 'secs': secs,
              'operation': None, 'operation_error': None}
    if isinstance(body, dict) and body.get('jsonrpc') == '2.0':
        answer['tool'] = tool_reply(body)
    if request.get('follow'):
        source = answer.get('tool') if 'tool' in answer else body
        operation = at(source, request['follow']) if isinstance(source, dict) else None
        if type(operation) is not int:
            answer['operation_error'] = f'no Operation id at {request["follow"]}'
        else:
            answer['operation'], answer['operation_error'] = follow(request, operation)
    return answer


def main():
    request = json.load(sys.stdin)
    ca_pem = request.pop('ca_pem', None)
    if ca_pem is None:
        answer = request_api(request)
    else:
        with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8') as trust:
            trust.write(ca_pem)
            trust.flush()
            answer = request_api({**request, 'ca': trust.name})
    print(json.dumps(answer))


if __name__ == '__main__':
    main()
