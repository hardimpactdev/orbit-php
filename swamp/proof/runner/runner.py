#!/usr/bin/env python3
"""The proof runner: `runner plan --file F` prints the batches and cases; `runner case ID --file F` runs one case;
`runner batch BATCH --file F` runs every case of a batch, several at a time; `runner job <family>:<command>` is the standalone proof
job of one command: build, plan, and for each batch reset the fleet to `base`, set up and run the batch, then write one verdict JSON.

Format and verdicts: docs/reference/verification-cases. A case ends with one JSON line of at most 1 KB; the receipt goes to
the evidence directory ($PROOF_EVIDENCE). Exit 0 passed, 1 failed, 2 unrun.
"""
import argparse
import concurrent.futures
import datetime
import json
import os
import subprocess
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
# The job's fleet reset: the shared fleet-reset callable (swamp/ansible/instance_fleet_reset.py) with its waits.
sys.path.insert(0, str(Path(__file__).resolve().parents[3] / 'tools/swamp-proof-guest'))
import fleet as fleet_module
import fleet_reset
import selection
import spec as spec_module
import steps

BATCHES = Path(__file__).resolve().parents[1] / 'batches.yaml'
LINE_LIMIT = 1000
CALL_LIMIT = 3   # the failed CLI calls a verdict keeps, the first ones


class OperationTimeout(Exception):
    """The CLI of a Node Operation (fleet.NODE_OPERATIONS) stopped waiting; its Operation may still hold the fleet."""


class Run:
    """The state of one case: bound names, the rules the case made, the baseline of `unchanged` and the evidence."""

    def __init__(self, fleet, spec, evidence, target=None, case=None):
        self.fleet, self.spec, self.evidence = fleet, spec, Path(evidence)
        self.target = target or spec.target   # the Node that plays the target of the file for this case
        self.cli_steps = [step for step in spec_module.case_steps(case) if step.name == 'cli'] if case else []
        self.names, self.rules, self.baseline, self.sources = {}, {}, {}, {}
        self.log, self.calls, self.acted, self.timings = [], 0, time.time(), {}
        self.shimmed, self.background = set(), []
        self.role_firewall_faults = set()
        self.executor_families = {}   # Node -> the executor families file executor_families changed, put back at cleanup
        self.agent_verifiers = {}   # Node ID -> the raw verifier columns agent_verifier_plant replaced, put back at cleanup
        self.database_recipients = {}   # Node -> the database recipient database_recipient_clear took off its record, put back at cleanup
        self.event_capture = None   # the file events_listen keeps the case's Reverb events in, on the nested Gateway
        self.failed_calls = []   # steps.failed_call of each CLI call whose expectation failed
        self.operation_wait = 0.0   # the seconds a Node Operation's CLI waited on its copy budget; the case timeout does not count them
        self.evidence.mkdir(parents=True, exist_ok=True)

    def cli(self, args, form='json', node=None):
        timeout = self.fleet.cli_timeout(args)
        started = time.monotonic()
        try:
            result = self.fleet.cli(args, timeout=timeout, form=form, **({'node': node} if node else {}))
        except subprocess.TimeoutExpired as error:
            if fleet_module.long_operation(args):
                raise OperationTimeout(f'{args[0]} CLI timed out after {error.timeout} seconds; Operation may still be running; batch stopped') from error
            raise
        finally:
            if timeout == fleet_module.COPY_OPERATION_SECONDS and fleet_module.long_operation(args):
                self.operation_wait += time.monotonic() - started
        return self.keep(result, 'json' if form == 'json' else 'txt')

    def cli_tty(self, args, script):
        return self.keep(self.fleet.cli_tty(args, script), 'txt')

    def keep(self, result, suffix):
        self.calls += 1
        (self.evidence / f'cli-{self.calls}.{suffix}').write_text(result['stdout'])
        (self.evidence / f'cli-{self.calls}.stderr').write_text(result['stderr'])
        return result

    def sleep(self, seconds):
        """Wait on the target Node, so that the wait is one fleet call and not a loop of the runner."""
        if seconds > 0:
            self.fleet.sh(self.target, f'sleep {int(seconds) + 1}', timeout=int(seconds) + 30)

    def evidence_text(self, name, text):
        (self.evidence / name).write_text(text)

    def value(self, name):
        if name in self.names:
            return self.names[name]
        found = spec_module.NODE_VALUE.match(name)
        if not found:
            raise steps.Infra(f'unbound placeholder ${{{name}}}')
        node, kind = found[1], found[2]
        if kind == 'id':
            return self.fleet.nodes[node]['node_id']
        if kind == 'wg':  # the WireGuard address the Gateway records for the Node: the source of fleet-internal rules
            key = (node, 'wg')
            if key not in self.sources:
                self.sources[key] = steps.node_address(self, node)
            return self.sources[key]
        key = (node, 6 if kind == 'src6' else 4)
        if key not in self.sources:
            self.sources[key] = self.source_of(*key)
        return self.sources[key]

    def source_of(self, node, family):
        """The address `node` really uses to reach the target, from the kernel route."""
        target = self.fleet.nodes[self.target].get('bridge6' if family == 6 else 'bridge')
        if target is None:
            raise steps.Infra(f'${{{node}.src6}}: {self.target} has no IPv6 address; the batch needs ipv6_addresses')
        words = self.fleet.sh(node, f'ip -{family} route get ' + target).stdout.split()
        if 'src' not in words:
            raise steps.Infra(f'no source address from {node} to {self.target}')
        return words[words.index('src') + 1]

    def resolve(self, value):
        if isinstance(value, str):
            whole = spec_module.PLACEHOLDER.fullmatch(value)
            if whole:
                return self.value(whole[1])
            return spec_module.PLACEHOLDER.sub(lambda match: str(self.value(match[1])), value)
        if isinstance(value, dict):
            return {key: self.resolve(item) for key, item in value.items()}
        if isinstance(value, list):
            return [self.resolve(item) for item in value]
        return value


def run_steps(run, items, section, failures, deadline):
    """Run the steps of one section. A setup failure raises Unrun; an act or expect failure is listed."""
    began = time.time()
    try:
        _run_steps(run, items, section, failures, deadline)
    finally:
        run.timings[section] = round(run.timings.get(section, 0) + time.time() - began, 2)


def _run_steps(run, items, section, failures, deadline):
    for index, step in enumerate(items):
        if time.time() > deadline + run.operation_wait:
            raise steps.Infra('the case timeout passed')
        started = time.time()
        resolved = run.resolve(step.args)
        expanded = spec_module.expand_args(step.name, resolved)
        if step.name == 'probe' and len(expanded) > 1:  # each blocked probe waits for its timeout; the probes do not depend on each other
            with concurrent.futures.ThreadPoolExecutor(len(expanded)) as pool:
                results = list(pool.map(lambda args: steps.FUNCTIONS['probe'](run, args), expanded))
        else:
            results = [steps.FUNCTIONS[step.name](run, args) for args in expanded]
        for found in results:
            run.log.append({'step': f'{section}[{index}] {step.name}', 'ok': not found, 'failed': found, 'secs': round(time.time() - started, 2)})
            if found and section == 'setup':
                raise steps.Unrun(found[0])
            failures.extend(f'{section}[{index}] {message}' for message in found)


def execute(case, fleet, spec, evidence, negative=False):
    """Run one case and return its verdict and the receipt. With `negative` the case breaks its own effect after `act`
    and is proven when each expectation named in `must_fail` fails."""
    started = time.time()
    deadline = started + case.timeout
    run = Run(fleet, spec, evidence, case.node, case)
    failures, verdict, cause = [], 'passed', None
    stop_batch = False
    try:
        if negative and (not case.negative or len(case.stages) > 1):
            raise steps.NotBuilt('negative needs a case with a negative key and one stage')
        run_steps(run, case.setup, 'setup', failures, deadline)
        for number, stage in enumerate(case.stages):
            steps.take_baseline(run, stage.expect)
            tag = f's{number}.' if len(case.stages) > 1 else ''
            run_steps(run, stage.act, tag + 'act', failures, deadline)
            run.acted = time.time()
            if negative:
                broken = []
                run_steps(run, case.negative['do'], 'negative', broken, deadline)
                if broken:
                    raise steps.Infra(broken[0])
            run_steps(run, stage.expect, tag + 'expect', failures, deadline)
        if negative:
            kept = [name for name in case.negative.get('must_fail') or [] if not any(f' {name}:' in message for message in failures)]
            if kept or not case.negative.get('must_fail'):
                verdict, cause, failures = 'failed', 'assertion', [f'negative: did not fail: {kept}' if kept else 'negative: must_fail names no expectation']
        elif failures:
            verdict, cause = 'failed', 'assertion'
    except OperationTimeout as error:
        verdict, cause, failures = 'failed', 'infrastructure', failures + [str(error)]
        stop_batch = True
    except steps.Unrun as error:
        verdict, cause, failures = 'unrun', 'precondition', [f'setup: {error}']
    except steps.Failed as error:
        verdict, cause, failures = 'failed', 'assertion', failures + [str(error)]
    except Exception as error:  # a step that could not run is a failed case, never a pass
        verdict, cause, failures = 'failed', 'infrastructure', failures + [f'{type(error).__name__}: {error}']
    try:
        steps.cleanup(run)
    except Exception as error:  # the next restore removes what is left
        failures.append(f'cleanup: {error}')
    result = {'id': case.id, 'verdict': verdict, 'secs': round(time.time() - started, 1)}
    if stop_batch:
        result['stop_batch'] = True
    if negative:
        result['negative'] = True
    if cause:
        result['cause'] = cause
        result['failed'] = failures
        if run.failed_calls:
            result['calls'] = run.failed_calls[:CALL_LIMIT]
    receipt = {**result, 'summary': case.summary, 'steps': run.log, 'phase_secs': run.timings, 'names': steps.redacted_names(run.names), 'sources': {f'{node}/v{family}': address for (node, family), address in run.sources.items()}, 'failed': failures}
    return result, receipt


def verdict_line(result):
    """One JSON line of at most 1 KB: long failure messages are cut and the failures that do not fit are counted. The failed CLI calls
    are kept before the messages: their exit code, error code and stderr name a cause that no message does."""
    failed = [message[:200] for message in result.get('failed', [])]
    calls = result.get('calls', [])
    for kept in range(len(calls), -1, -1):
        for shown in range(len(failed), -1, -1):
            trimmed = failed[:shown] + ([f'+{len(failed) - shown} more'] if shown < len(failed) else [])
            line = json.dumps({**result, **({'failed': trimmed} if failed else {}), **({'calls': calls[:kept]} if calls else {})},
                              separators=(', ', ': '))
            if len(line) <= LINE_LIMIT:
                return line
    return line[:LINE_LIMIT]


def plan_lines(spec):
    """One line a batch, for the workflow's forEach: `BATCH SETUP CASE...`, SETUP is 1 when the batch declares setup steps."""
    return [' '.join([batch['batch'], '1' if spec.batches[batch['batch']].get('setup') else '0', *batch['cases']]) for batch in spec_module.plan(spec)]


def command_plan(args):
    spec = spec_module.load(args.file, args.batches)
    if args.json:
        print(json.dumps(selection.definitions(Path(args.file).read_text(), Path(args.batches).read_text())[0], sort_keys=True))
        return 0
    if args.lines:
        print('\n'.join(plan_lines(spec)))
        return 0
    if args.budgets:
        print('\n'.join(f"{batch['batch']} {batch['budget_seconds'] - spec_module.BATCH_START_SECONDS}" for batch in spec_module.plan(spec)))
        return 0
    print(f'{spec.command}  {len(spec.cases)} cases')
    for batch in spec_module.plan(spec):
        print(f"batch {batch['batch']}: {batch['summary']}")
        for case_id in batch['cases']:
            case = spec.case(case_id)
            lock = {'all': 'alone', 'node': 'alone on its Node', 'read': 'reads its Node'}[case.lock]
            print(f'  {case_id}  on {case.node}, {lock}  covers {case.covers}')
            if args.steps:
                for step in case.setup + [item for stage in case.stages for item in stage.act + stage.expect]:
                    print(f'    {step.where.split(" ", 2)[-1]} {step.name} {json.dumps(step.args, sort_keys=True)}')
    return 0


def command_replay(args):
    base = Path(args.base_file)
    before = base.read_text() if base.is_file() else None
    ids = selection.replay_cases(before, Path(args.file).read_text(),
                                 Path(args.base_batches).read_text(), Path(args.batches).read_text())
    print(' '.join(ids))
    return 0


def run_case(case, fleet, spec, root, negative=False, discovery=0):
    """Run one case and write its receipt under `root/<case id>/<time>`. Returns the result."""
    evidence = case_evidence(root, case)
    result, receipt = execute(case, fleet, spec, evidence, negative)
    receipt['phase_secs']['discover'] = discovery
    try:
        (evidence / 'receipt.json').write_text(json.dumps(receipt, indent=2, default=str))
    except OSError as error:
        if not result.get('stop_batch'):
            raise
        # Losing the receipt must not lose the stop: its Operation can still hold the fleet.
        result['failed'].append(f'receipt: {error}')
    print('evidence ' + str(evidence), file=sys.stderr)
    return result


def case_evidence(root, case):
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    return Path(root) / case.id / stamp


def stopped_receipt(root, case, result, discovery):
    evidence = case_evidence(root, case)
    evidence.mkdir(parents=True, exist_ok=True)
    receipt = {**result, 'summary': case.summary, 'steps': [], 'phase_secs': {'discover': discovery}, 'names': {}, 'sources': {}}
    (evidence / 'receipt.json').write_text(json.dumps(receipt, indent=2))
    print('evidence ' + str(evidence), file=sys.stderr)


def command_case(args):
    spec = spec_module.load(args.file, args.batches)
    case = spec.case(args.id)
    root = Path(args.evidence or fleet_module.evidence_root())
    discovered = time.time()
    try:
        fleet = fleet_module.from_environment()
        fleet.prepare_cli_callers(spec_module.case_steps(case))
    except fleet_module.FleetError as error:
        result = {'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [str(error)]}
        print(verdict_line(result))
        return 1
    result = run_case(case, fleet, spec, root, args.negative, round(time.time() - discovered, 2))
    print(verdict_line(result))
    return {'passed': 0, 'failed': 1, 'unrun': 2}[result['verdict']]


def may_start(case, active):
    """Several readers may share a Node. A writer holds its Node, and a global case holds the fleet."""
    if any(other.lock == 'all' for other in active):
        return False
    if case.lock == 'all':
        return not active
    return all(other.node != case.node or (other.lock == case.lock == 'read') for other in active)


def schedule(cases, limit, work):
    """Run `work(case)` for the cases, at most `limit` at a time, and yield `(case, result)` as each ends. The cases that share the fleet
    with others go first, in file order; the ones that run alone follow. A case waits for its Node lock, and the next that can start goes on."""
    waiting = [case for case in cases if case.lock != 'all'] + [case for case in cases if case.lock == 'all']
    running = {}
    stopped_by = None
    with concurrent.futures.ThreadPoolExecutor(limit) as pool:
        while waiting or running:
            if stopped_by:
                for case in waiting:
                    yield case, {'id': case.id, 'verdict': 'unrun', 'cause': 'infrastructure', 'secs': 0,
                                 'blocked_by': stopped_by, 'failed': [f'batch stopped after {stopped_by}: a Node Operation CLI timed out; Operation may still be running']}
                waiting.clear()
                if not running:
                    break
            for case in list(waiting):
                if len(running) < limit and may_start(case, list(running.values())):
                    waiting.remove(case)
                    running[pool.submit(work, case)] = case
            done, _ = concurrent.futures.wait(running, return_when=concurrent.futures.FIRST_COMPLETED)
            for future in done:
                case, result = running.pop(future), future.result()
                if result.get('stop_batch'):
                    stopped_by = case.id
                yield case, result


def verdict_lines(results):
    """Keep every verdict. Swamp stores full outputs as data artifacts; history tails are not reports."""
    return [verdict_line(result) for result in sorted(results, key=lambda result: result['verdict'] == 'passed')]


def batch_cases(spec, batch, only=None):
    """The cases of one batch, or only those `only` names (their IDs in one string, separated by spaces)."""
    if batch not in spec.batches:
        raise spec_module.SpecError('unknown batch: ' + batch)
    cases = [case for case in spec.cases if case.batch == batch]
    if only is not None:
        wanted = only.split()
        unknown = [name for name in wanted if name not in {case.id for case in cases}]
        if unknown:
            raise spec_module.SpecError(f'unknown case in batch {batch}: {unknown[0]}')
        cases = [case for case in cases if case.id in wanted]
    return cases


def run_batch(cases, fleet, spec, root, limit, discovery):
    """Run the cases on a prepared fleet, at most `limit` at a time; one result a case."""
    def work(case):
        try:
            return run_case(case, fleet, spec, root, False, discovery)
        except Exception as error:  # a case whose receipt cannot be written is a failed case, never a pass
            return {'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [f'{type(error).__name__}: {error}']}

    results = []
    for case, result in schedule(cases, limit, work):
        if result.get('blocked_by'):
            try:
                stopped_receipt(root, case, result, discovery)
            except OSError as error:
                result['failed'].append(f'receipt: {error}')
        results.append(result)
    return results


def command_batch(args):
    """Run the cases of one batch with the fleet (guests, addresses, Node IDs) read once. One verdict line a case, those that did not pass first.
    The exit status is the worst verdict. `--only` names the cases to run, in one argument."""
    spec = spec_module.load(args.file, args.batches)
    cases = batch_cases(spec, args.batch, args.only)
    root = Path(args.evidence or fleet_module.evidence_root())
    limit = args.parallel or spec.parallel
    discovered = time.time()
    try:
        fleet = fleet_module.from_environment()
        fleet.prepare_cli_callers([step for case in cases for step in spec_module.case_steps(case)])
    except fleet_module.FleetError as error:
        print('\n'.join(verdict_lines([{'id': case.id, 'verdict': 'failed', 'cause': 'infrastructure', 'secs': 0, 'failed': [str(error)]} for case in cases])))
        return 1
    results = run_batch(cases, fleet, spec, root, limit, round(time.time() - discovered, 2))
    print('\n'.join(verdict_lines(results)), flush=True)
    verdicts = {result['verdict'] for result in results}
    return 1 if 'failed' in verdicts else 2 if 'unrun' in verdicts else 0


def record_fingerprint(fleet, directory, batch):
    """The fleet as the batch finds it, before its setup: `fingerprint.json` in the batch's evidence, and one JSON line after the setup line.
    Evidence, never a verdict: a read or a write that fails is named in `error`."""
    try:
        mark = fleet_module.fingerprint(fleet)
    except Exception as error:  # evidence only: nothing here may stop the batch
        mark = {'error': f'fingerprint: {type(error).__name__}'}
    try:
        directory.mkdir(parents=True, exist_ok=True)
        (directory / 'fingerprint.json').write_text(json.dumps({'batch': batch, 'at': round(time.time(), 1), **mark}) + '\n')
    except Exception as error:  # evidence only
        mark = {**mark, 'error': '; '.join(filter(None, [mark.get('error'), f'fingerprint.json: {type(error).__name__}']))}
    return mark


def setup_batch(spec, batch, root, mode='full'):
    """Prepare the fleet and run the setup steps a batch declares. `{failed, secs, fingerprint, agent, setup, fleet}`: `fleet` is the
    prepared fleet, None when the preparation failed. `mode` `base` verifies a proof-ready base first (fleet.prepare_fleet); only the
    job asks for it, right after its reset to that base."""
    if batch not in spec.batches:
        raise spec_module.SpecError('unknown batch: ' + batch)
    started = time.time()
    failures, mark, fleet = [], None, None
    directory = root / ('batch-' + batch)
    try:
        items = spec_module.expand_steps(spec.batches[batch].get('setup') or [], 'setup', f'batch {batch} setup', {}, {}, {})
        fleet = fleet_module.prepare(mode, evidence=directory / 'fleet-setup.log')
        mark = record_fingerprint(fleet, directory, batch)
        fleet.prepare_cli_callers(items)
        run = Run(fleet, spec, directory)
        run_steps(run, items, 'setup', failures, time.time() + 120)
    except steps.Unrun as error:
        failures.append(str(error))
    except Exception as error:
        failures.append(f'{type(error).__name__}: {error}')
    return {'failed': failures, 'secs': round(time.time() - started, 1), 'fingerprint': mark,
            'agent': fleet.agent if fleet is not None else None, 'setup': fleet.setup if fleet is not None else None, 'fleet': fleet}


def setup_failures(setup):
    return [message[:4000 if setup['fleet'] is None and message.startswith('FleetError: ') else 200]
            for message in setup['failed'][:3]]


def command_setup(args):
    """Run the setup steps a batch declares, on the fleet. One JSON line; exit 1 when a step fails or is not built."""
    spec = spec_module.load(args.file, args.batches)
    done = setup_batch(spec, args.batch, Path(args.evidence or fleet_module.evidence_root()))
    failures = setup_failures(done)
    print(json.dumps({'batch': args.batch, 'setup': 'failed' if failures else 'ok', 'secs': done['secs'], 'failed': failures}))
    if done['fingerprint'] is not None:
        print(json.dumps({'batch': args.batch, 'fingerprint': done['fingerprint']}))
    if done['agent'] is not None:
        print(json.dumps({'batch': args.batch, 'agent': done['agent']}))
    if done['setup'] is not None:
        print(json.dumps({'batch': args.batch, 'prepare': done['setup']}))
    return 1 if failures else 0


def command_build(args):
    """Prepare the delivery of the checkout's agent source once for the run: the pin's artifacts, or a build, each cached by delivery and commit
    (fleet.candidate_delivery). One JSON line that names the commit; exit 1 when it fails, which fails the run."""
    try:
        manifest, _folder, source = fleet_module.candidate_delivery(build=True)
    except fleet_module.FleetError as error:
        print(json.dumps({'build': 'failed', 'failed': [str(error)[:300]]}))
        return 1
    print(json.dumps({'build': 'ok', 'agent': {'commit': manifest['commit'], 'version': manifest['version'], 'source': source,
                                                'executor_sha256': manifest['artifacts'][fleet_module.EXECUTOR_KEY]['sha256']}}))
    return 0


def command_prepare_base(args):
    """Make the fleet a proof-ready base (docs/reference/verification-cases.mdx#the-proof-ready-base): the agent delivery of the checkout
    (built or fetched once, cached by commit, `build`), then the whole batch setup, then a stamp on each nested guest that the job's
    setup verifies after each reset. Run it on the fleet whose snapshot becomes `base`, as the last change before the snapshot. One
    JSON line; exit 1 when a step fails, and then no guest holds a stamp that verifies. `--check` changes nothing: it verifies the
    stamps of the running fleet for this checkout, as the job would, and exits 0 when they hold (`current`), 4 when not (`stale`)."""
    began = time.monotonic()
    if args.check:
        try:
            fleet_module.prepare('check')
        except fleet_module.FleetError as error:
            stale = error.returncode == 4  # fleet.py exits 4 on a stamp that does not hold
            print(json.dumps({'prepare_base': 'stale' if stale else 'failed', 'failed': [str(error)]}))
            return 4 if stale else 1
        print(json.dumps({'prepare_base': 'current', 'secs': {'total': round(time.monotonic() - began, 1)}}))
        return 0
    try:
        manifest, _folder, source = fleet_module.candidate_delivery(build=True)
        build = round(time.monotonic() - began, 1)
        fleet = fleet_module.prepare('stamp')
    except fleet_module.FleetError as error:
        print(json.dumps({'prepare_base': 'failed', 'failed': [str(error)]}))
        return 1
    print(json.dumps({'prepare_base': 'ok', 'agent': {'commit': manifest['commit'], 'version': manifest['version'], 'source': source},
                      'inputs': fleet.setup.get('inputs'), 'secs': {'build': build, 'total': round(time.monotonic() - began, 1)},
                      'phases': fleet.setup.get('phases')}))
    return 0


# The standalone proof job of one command (docs/reference/verification-cases.mdx#the-proof-job). It runs inside a copy that holds the
# nested fleet, a migration clone or a CI runner's copy alike, and never through the orbit CLI or a Gateway Operation: the CLI calls of
# the cases are the command under test, not the proof's orchestration.
PROOF_ROOT = Path(__file__).resolve().parents[1]
JOB_EXIT = {'passed': 0, 'failed': 1}


def cases_file_of(command, root=PROOF_ROOT):
    """The cases file whose `command:` is `command`: first `<root>/<family>/<rest>.cases.yaml` (`node:role:add` is
    `node/role-add.cases.yaml`), then any other `<root>/*/*.cases.yaml`."""
    family, _, rest = command.partition(':')
    if not family or not rest or '/' in command:
        raise spec_module.SpecError(f'{command}: name a command as <family>:<command>, for example firewall:allow')
    direct = root / family / (rest.replace(':', '-') + '.cases.yaml')
    for path in [direct, *sorted(path for path in root.glob('*/*.cases.yaml') if path != direct)]:
        if path.is_file() and declared_command(path) == command:
            return path
    raise spec_module.SpecError(f'no cases file under {root} declares command: {command}')


def declared_command(path):
    for line in path.read_text().splitlines():
        if line.startswith('command:'):
            return line.split(':', 1)[1].split('#', 1)[0].strip().strip('\'"')
    return None


def checkout_identity(checkout=fleet_module.CHECKOUT):
    """The Orbit commit the job proves: HEAD, its branch, and whether tracked files differ from it."""
    def git(*args):
        done = subprocess.run(['git', '-C', str(checkout), *args], capture_output=True, text=True, timeout=30, stdin=subprocess.DEVNULL)
        return done.stdout.strip() if done.returncode == 0 else None
    status = git('status', '--porcelain', '--untracked-files=no')
    return {'commit': git('rev-parse', 'HEAD'), 'branch': git('rev-parse', '--abbrev-ref', 'HEAD'),
            'dirty': None if status is None else bool(status)}


def unrun(cases, batch, reason):
    return [{'id': case.id, 'batch': batch, 'verdict': 'unrun', 'cause': 'infrastructure', 'secs': 0, 'failed': [reason[:400]]} for case in cases]


def summarize(results):
    counts = {verdict: sum(1 for result in results if result['verdict'] == verdict) for verdict in ('passed', 'failed', 'unrun')}
    return {'total': len(results), **counts}


def job_passed(results):
    """Only when every planned case ran and passed."""
    return bool(results) and all(result['verdict'] == 'passed' for result in results)


def write_verdict(path, verdict):
    path.parent.mkdir(parents=True, exist_ok=True)
    staged = path.with_name(f'.{path.name}.{os.getpid()}')
    staged.write_text(json.dumps(verdict, indent=2, default=str) + '\n')
    staged.replace(path)


def job_settings(args, env=os.environ):
    """Every place and name the job uses, from its arguments, else the environment, else the defaults of a copy."""
    stamp = datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%SZ')
    root = Path(args.evidence or env.get('PROOF_EVIDENCE') or Path.cwd() / 'proof-evidence') / f"job-{args.operation.replace(':', '-')}-{stamp}"
    return {
        'snapshot': args.snapshot or env.get('ORBIT_PROOF_SNAPSHOT') or fleet_reset.SNAPSHOT,
        'incus_project': args.incus_project or env.get('ORBIT_PROOF_INCUS_PROJECT') or None,
        'club_key_file': args.club_key_file or env.get('ORBIT_PROOF_CLUB_KEY_FILE') or None,
        'club_key_path': args.club_key_path or env.get('ORBIT_PROOF_CLUB_KEY_PATH') or fleet_reset.CLUB_KEY,
        'evidence': root,
        'verdict': Path(args.verdict or env.get('ORBIT_PROOF_VERDICT') or root / 'verdict.json'),
    }


def command_job(args, env=os.environ):
    """Build, plan the command's cases, and for each batch reset the fleet, set up and run it. One verdict JSON; exit 0 only when every
    case passed, 3 when the cases file is refused (no verdict), 1 otherwise."""
    began, started_at = time.monotonic(), datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='seconds')
    # The Club key given as text: read once and taken out of the environment, so no child process (the build, a step) inherits it.
    club_text = env.get('ORBIT_PROOF_CLUB_KEY') or None
    env.pop('ORBIT_PROOF_CLUB_KEY', None)
    os.environ.pop('ORBIT_PROOF_CLUB_KEY', None)
    settings = job_settings(args, env)
    if settings['incus_project']:
        # The steps' Incus calls run as this user and read INCUS_PROJECT; the reset's go through `sudo -n`, which drops it, so the reset's
        # Host passes the project to each call itself.
        os.environ['INCUS_PROJECT'] = settings['incus_project']
    cases_file = Path(args.file) if args.file else cases_file_of(args.operation)
    spec = spec_module.load(cases_file, args.batches)
    if spec.command != args.operation:
        raise spec_module.SpecError(f'{cases_file}: declares command {spec.command}, not {args.operation}')
    planned = spec_module.plan(spec)
    planned_cases = sum(len(batch['cases']) for batch in planned)
    if args.batch:
        unknown = sorted(set(args.batch) - {batch['batch'] for batch in planned})
        if unknown:
            raise spec_module.SpecError(f'no case of {args.operation} is in batch {unknown[0]}')
        planned = [batch for batch in planned if batch['batch'] in args.batch]
    if args.case:
        # Case-level selection (CI runs only the added or changed cases and the users of a changed fixture): each named case must be
        # runnable and inside the batches chosen so far. A batch keeps only its named cases; a batch with none of them is dropped.
        wanted = list(dict.fromkeys(args.case))
        held = {case_id for batch in planned for case_id in batch['cases']}
        for case_id in wanted:
            if case_id in spec.waiting:
                raise spec_module.SpecError(f'case {case_id} of {args.operation} waits ({spec.waiting[case_id].waits}); it cannot run')
            if case_id not in held:
                where = ' in the chosen batches' if args.batch else ''
                raise spec_module.SpecError(f'no case {case_id} of {args.operation}{where}')
        planned = [{**batch, 'cases': [case_id for case_id in batch['cases'] if case_id in wanted]} for batch in planned]
        planned = [batch for batch in planned if batch['cases']]
    selected = {batch['batch']: batch['cases'] for batch in planned}
    root, verdict_path = settings['evidence'], settings['verdict']
    root.mkdir(parents=True, exist_ok=True)
    verdict = {'job': args.operation, 'file': str(cases_file.relative_to(fleet_module.CHECKOUT) if cases_file.is_relative_to(fleet_module.CHECKOUT) else cases_file),
               'orbit': checkout_identity(), 'snapshot': settings['snapshot'], 'incus_project': settings['incus_project'],
               'evidence': str(root), 'started_at': started_at, 'agent': None, 'secs': {}, 'batches': [], 'cases': [],
               'waiting': [{'id': case.id, 'reason': case.waits} for case in spec.waiting.values()],
               # A run of some batches (--batch) or cases (--case) proves only those: `partial` and the full plan's count keep a partial pass
               # from reading as a full one.
               'scope': {'partial': bool(args.batch or args.case), 'batches': [batch['batch'] for batch in planned],
                         'batch_filter': args.batch or None, 'case_filter': list(dict.fromkeys(args.case)) if args.case else None,
                         'planned_cases': planned_cases, 'selected_cases': sum(len(batch['cases']) for batch in planned)}}
    results = []
    print(f'job {args.operation}: {sum(len(batch["cases"]) for batch in planned)} cases in {len(planned)} batches, evidence {root}', file=sys.stderr, flush=True)

    at = time.monotonic()
    try:
        manifest, _folder, source = fleet_module.candidate_delivery(build=True)
        verdict['agent'] = {'commit': manifest['commit'], 'version': manifest['version'], 'source': source,
                            'executor_sha256': manifest['artifacts'][fleet_module.EXECUTOR_KEY]['sha256']}
        built = None
    except fleet_module.FleetError as error:
        built = f'build: {error}'
    verdict['secs']['build'] = round(time.monotonic() - at, 1)

    host = fleet_reset.Host.local(project=settings['incus_project'])
    for batch in planned:
        name = batch['batch']
        cases = batch_cases(spec, name, ' '.join(selected[name]) if args.case else None)
        entry = {'batch': name, 'cases': batch['cases'], 'secs': {}}
        verdict['batches'].append(entry)
        if built:
            results += unrun(cases, name, built)
            continue
        print(f'batch {name}: reset to {settings["snapshot"]}', file=sys.stderr, flush=True)
        at = time.monotonic()
        try:
            entry['reset'] = fleet_reset.reset(host, settings['snapshot'], club_key_file=settings['club_key_file'], club_key_text=club_text,
                                               club_key_path=settings['club_key_path'], ready_seconds=args.ready_seconds)
        except fleet_reset.ResetError as error:
            entry['reset'] = {'error': str(error)[:400]}
            results += unrun(cases, name, f'fleet reset: {error}')
            continue
        finally:
            entry['secs']['reset'] = round(time.monotonic() - at, 1)
        print(f'batch {name}: setup', file=sys.stderr, flush=True)
        # Right after the reset the fleet is the snapshot as it was taken: a proof-ready base lets the setup skip its plays.
        setup = setup_batch(spec, name, root, mode='base')
        entry['secs']['setup'] = setup['secs']
        entry['fingerprint'] = setup['fingerprint']
        entry['prepare'] = setup['setup']
        if setup['failed'] or setup['fleet'] is None:
            entry['setup'] = {'failed': setup_failures(setup)}
            if setup['fleet'] is None:
                for message in entry['setup']['failed']:
                    if message.startswith('FleetError: '):
                        print(f'batch {name}: {message}', file=sys.stderr, flush=True)
            summaries = [message.partition('\n')[0] for message in entry['setup']['failed']]
            results += unrun(cases, name, 'batch setup: ' + '; '.join(summaries))
            continue
        fleet = setup['fleet']
        try:
            fleet.prepare_cli_callers([step for case in cases for step in spec_module.case_steps(case)])
        except fleet_module.FleetError as error:
            results += unrun(cases, name, f'batch setup: {error}')
            continue
        print(f'batch {name}: {len(cases)} cases', file=sys.stderr, flush=True)
        at = time.monotonic()
        ran = run_batch(cases, fleet, spec, root, args.parallel or spec.parallel, setup['secs'])
        entry['secs']['cases'] = round(time.monotonic() - at, 1)
        results += [{**result, 'batch': name, 'evidence': str(root / result['id'])} for result in ran]

    verdict['cases'] = results
    verdict['summary'] = summarize(results)
    verdict['ok'] = job_passed(results)
    verdict['ended_at'] = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec='seconds')
    verdict['secs']['total'] = round(time.monotonic() - began, 1)
    write_verdict(verdict_path, verdict)
    summary = verdict['summary']
    scope = verdict['scope']
    print(json.dumps({'job': args.operation, 'ok': verdict['ok'], **summary, 'commit': verdict['orbit']['commit'],
                      **({'partial': True, 'batches': scope['batches'], 'planned_cases': scope['planned_cases']} if scope['partial'] else {}),
                      'secs': verdict['secs']['total'], 'verdict': str(verdict_path)}))
    return JOB_EXIT['passed' if verdict['ok'] else 'failed']



def main(argv=None):
    parser = argparse.ArgumentParser(prog='runner')
    commands = parser.add_subparsers(dest='command', required=True)
    plan = commands.add_parser('plan', help='print the ordered batches and cases; no fleet')
    plan.add_argument('--json', action='store_true', help='print canonical expanded case definitions; no fleet')
    plan.add_argument('--steps', action='store_true', help='also print the resolved steps')
    plan.add_argument('--lines', action='store_true', help='print one line a batch, `BATCH SETUP CASE...`, for the workflow')
    plan.add_argument('--budgets', action='store_true', help='print one line a batch, `BATCH SECONDS`: what its own deadline leaves its runner step after the reset and setup bounds')
    replay = commands.add_parser('replay', help='list added or changed fails_on_base cases; no fleet')
    replay.add_argument('--base-file', required=True)
    replay.add_argument('--base-batches', required=True)
    case = commands.add_parser('case', help='run one case on the nested fleet')
    case.add_argument('id')
    case.add_argument('--negative', action='store_true')
    case.add_argument('--evidence')
    setup = commands.add_parser('setup', help='run the setup steps of one batch on the fleet')
    setup.add_argument('batch')
    setup.add_argument('--evidence')
    batch = commands.add_parser('batch', help='run every case of one batch on the fleet, several at a time')
    batch.add_argument('batch')
    batch.add_argument('--evidence')
    batch.add_argument('--parallel', type=int, help='cases at a time; the cases file sets the default')
    batch.add_argument('--only', help='run only these cases of the batch: their IDs in one argument, separated by spaces')
    commands.add_parser('build', help='build the agent source of the checkout for the nested Nodes, once a commit; no fleet')
    prepare_base = commands.add_parser('prepare-base', help='make the running fleet a proof-ready base: build, the whole batch setup, and a stamp '
                                                            'on each nested guest that the job verifies after each reset; run it last before the snapshot `base`')
    prepare_base.add_argument('--check', action='store_true', help='change nothing: exit 0 when the stamps of the running fleet hold for this '
                                                                   'checkout, 4 when not')
    job = commands.add_parser('job', help='the standalone proof job of one command, inside a copy with the nested fleet: build, plan, '
                                          'reset each batch to the snapshot, set up and run it, write the verdict; exit 0 only when every case passed, '
                                          '3 when the cases file is refused, 1 otherwise')
    job.add_argument('operation', metavar='FAMILY:COMMAND', help='the command to prove, for example firewall:allow')
    job.add_argument('--file', help='the cases file; default: the swamp/proof/<family>/*.cases.yaml that declares the command')
    job.add_argument('--batch', action='append', help='run only this batch; repeat for more. The verdict then says `partial` and names the '
                                                      'full plan\'s case count')
    job.add_argument('--case', action='append', help='run only this case (its batch still resets and sets up); repeat for more. A case that '
                                                     'waits, or is not in the cases file (or in the --batch batches), is refused. The verdict '
                                                     'then says `partial` and names the full plan\'s case count')
    job.add_argument('--snapshot', help=f'the snapshot the reset restores (env ORBIT_PROOF_SNAPSHOT; default {fleet_reset.SNAPSHOT})')
    job.add_argument('--incus-project', help='the inner Incus project of the nested fleet (env ORBIT_PROOF_INCUS_PROJECT; default the client\'s '
                                             'current one); the reset passes it to each of its Incus calls')
    job.add_argument('--club-key-file', help='a file that holds the Swamp Club key, written into the copy before each reset (env ORBIT_PROOF_CLUB_KEY_FILE, '
                                             'or the key itself in ORBIT_PROOF_CLUB_KEY); default: the copy must already hold it')
    job.add_argument('--club-key-path', help=f'where the copy keeps the Club key (env ORBIT_PROOF_CLUB_KEY_PATH; default {fleet_reset.CLUB_KEY})')
    job.add_argument('--evidence', help='the evidence folder; the job writes into a new folder in it (env PROOF_EVIDENCE; default ./proof-evidence)')
    job.add_argument('--verdict', help='where to write the verdict JSON (env ORBIT_PROOF_VERDICT; default verdict.json in the job\'s evidence folder)')
    job.add_argument('--parallel', type=int, help='cases at a time; the cases file sets the default')
    job.add_argument('--ready-seconds', type=int, default=fleet_reset.READY_SECONDS, help='the bound of the readiness wait after each reset')
    job.add_argument('--batches', default=str(BATCHES))
    for command in (plan, replay, case, setup, batch):
        command.add_argument('--file', required=True)
        command.add_argument('--batches', default=str(BATCHES))
    args = parser.parse_args(argv)
    try:
        if args.command == 'build':
            return command_build(args)
        if args.command == 'prepare-base':
            return command_prepare_base(args)
        if args.command == 'job':
            return command_job(args)
        return {'plan': command_plan, 'replay': command_replay, 'case': command_case, 'setup': command_setup, 'batch': command_batch}[args.command](args)
    except spec_module.SpecError as error:
        print(f'cases file refused: {error}', file=sys.stderr)
        return 3


if __name__ == '__main__':
    sys.exit(main())
