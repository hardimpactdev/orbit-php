"""Required checks: every selected job, and a selected proof, gates the result."""
import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SOURCE = (ROOT / '.github/workflows/swamp-shape.yml').read_text()


class RequiredGateTest(unittest.TestCase):
    def test_git_build_watch_jobs_have_total_time_limits(self):
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/git-build-watch.yml').read_text())
        for name, maximum in (('check', 10), ('publish', 5)):
            with self.subTest(job=name):
                minutes = workflow['jobs'][name].get('timeout-minutes')
                self.assertIs(type(minutes), int, 'set an explicit total job timeout')
                self.assertGreater(minutes, 0)
                self.assertLessEqual(minutes, maximum)

    def test_git_build_watch_creates_an_unassigned_issue(self):
        import json
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/git-build-watch.yml').read_text())
        script = next(step['with']['script'] for step in workflow['jobs']['publish']['steps']
                      if 'script' in step.get('with', {}))
        harness = """
            const calls = [];
            const context = {repo: {owner: 'hardimpactdev', repo: 'orbit'}};
            const github = {
              paginate: async () => [],
              rest: {issues: {listForRepo: () => {}, create: async payload => calls.push(payload)}}
            };
            const require = () => ({readFileSync: () => '<!-- orbit-git-build-watch -->\\nNew Git build'});
        """
        result = subprocess.run(['node', '-e', harness + '\n(async () => {\n' + script
                                 + '\nconsole.log(JSON.stringify(calls));\n})();'],
                                text=True, capture_output=True, check=True, timeout=10)
        self.assertEqual(json.loads(result.stdout), [{
            'owner': 'hardimpactdev', 'repo': 'orbit',
            'title': 'Review Git recipe security updates',
            'body': '<!-- orbit-git-build-watch -->\nNew Git build',
        }])

    def test_local_fixture_times_are_never_committed(self):
        paths = subprocess.check_output([
            'git', 'ls-files', '-z', '--', 'ci-unit-times.json', '**/ci-unit-times.json',
        ], cwd=ROOT, text=True, timeout=10).strip('\0')
        self.assertEqual(paths, '', 'ci-unit-times.json: this is a local run output; remove it')

    def test_main_push_dispatches_cli_release_after_the_release_inputs_without_a_variable_gate(self):
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        block = caller.split('  cli-release:\n', 1)[1]
        condition = next(line.strip() for line in block.splitlines() if line.startswith('    if:'))
        self.assertEqual(condition, "if: always() && needs.main-release-inputs.result == 'success' && github.ref == 'refs/heads/main' && "
                                    "contains(fromJSON('[\"push\", \"workflow_dispatch\"]'), github.event_name)")
        self.assertIn('    needs: main-release-inputs\n', block)
        # Only that job's own result gates the dispatch. The implicit success() would also skip it when an unselected test
        # job in Required's needs was skipped at job level (main 4e4cf83d, d9d10a93, 02f630f8 dispatched no release).
        skippable = [name for name in ('gateway-tests', 'cli-tests')
                     if "if: ${{ toJSON(fromJSON(needs.changes.outputs.jobs)['" + name + "']) != 'false' }}" in caller]
        self.assertTrue(skippable, 'the test assumes job-level skips in Required needs; update it if they are gone')
        self.assertIn('      actions: write\n', block)
        self.assertIn('gh workflow run orbit-cli-release.yml --repo "$GITHUB_REPOSITORY" --ref main -f commit="$GITHUB_SHA"', block)
        self.assertEqual(caller.count('gh workflow run orbit-cli-release.yml'), 1,
                         'main delivery must dispatch the CLI release only once')

    def test_agent_lock_changes_reuse_cache_only_with_the_same_toolchain_and_platform(self):
        import re
        import yaml
        action = yaml.safe_load((ROOT / '.github/actions/agent-cargo-cache/action.yml').read_text())
        steps = action['runs']['steps']
        restore = next(step for step in steps if step.get('uses', '').startswith('actions/cache/restore@'))['with']
        primary = restore['key']
        prefixes = restore['restore-keys'].splitlines()

        def render(template, os='Linux', arch='X64', compiler='rust-A', lock='lock-A', prefix=action['inputs']['key-prefix']['default']):
            values = {'runner.os': os, 'runner.arch': arch, 'steps.rust.outputs.version': compiler,
                      'inputs.key-prefix': prefix}
            return re.sub(r'\$\{\{\s*(.*?)\s*\}\}',
                          lambda match: lock if match[1].startswith('hashFiles(') else values[match[1]], template)

        previous = render(primary)
        current = render(primary, lock='lock-B')
        self.assertNotEqual(previous, current)
        restore = [render(prefix, lock='lock-B') for prefix in prefixes]
        self.assertTrue(any(previous.startswith(prefix) for prefix in restore), 'lock change loses the warm dependency cache')
        for changed in ({'os': 'macOS'}, {'arch': 'ARM64'}, {'compiler': 'rust-B'}, {'prefix': 'agent-release-ci-x86_64-unknown-linux-musl'}):
            with self.subTest(changed=changed):
                incompatible = render(primary, **changed)
                self.assertFalse(any(incompatible.startswith(prefix) for prefix in restore))

    def test_only_main_saves_the_agent_cargo_cache_and_the_agent_job_never_waits_for_a_save(self):
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']
        action = yaml.safe_load((ROOT / '.github/actions/agent-cargo-cache/action.yml').read_text())
        steps = action['runs']['steps']
        # A pull request and a merge queue run read the caches of main only, and nothing reads what they save. A save
        # after a cold build ran past the Rust agent job's limit and cancelled it with every check passed (run
        # 45636265861). So that job only restores, and the job on main saves under the key it reads.
        restore = next(step for step in steps if step.get('uses', '').startswith('actions/cache/restore@'))
        save = next(step for step in steps if step.get('uses', '').startswith('actions/cache@'))
        self.assertEqual(2, sum('actions/cache' in step.get('uses', '') for step in steps))
        self.assertEqual("inputs.save != 'true'", restore['if'])
        self.assertEqual("inputs.save == 'true'", save['if'])
        self.assertEqual(restore['with'], save['with'])
        self.assertEqual({'~/.cargo/registry', '~/.cargo/git', 'apps/agent/target'}, set(save['with']['path'].splitlines()))
        self.assertEqual('false', action['inputs']['save']['default'])
        # The key names the compiler that the action's own step installed.
        self.assertLess(next(index for index, step in enumerate(steps) if step.get('id') == 'rust'), steps.index(restore))
        self.assertIn('steps.rust.outputs.version', save['with']['key'])
        self.assertTrue(save['with']['key'].endswith('-dependencies'))

        uses = './.github/actions/agent-cargo-cache'
        agent = workflow['agent']
        self.assertEqual([{'uses': uses}], [step for step in agent['steps'] if 'agent-cargo-cache' in step.get('uses', '')])
        self.assertNotIn('actions/cache', json.dumps(agent))
        self.assertEqual('${{ matrix.timeout }}', agent['timeout-minutes'])
        self.assertIn('agent', workflow['required']['needs'])
        self.assertFalse(agent['strategy']['fail-fast'])
        self.assertEqual(['check and lint', 'test'], [entry['duty'] for entry in agent['strategy']['matrix']['include']])
        self.assertNotIn('continue-on-error', json.dumps(agent))
        commands = {step['run']: step['if'] for step in agent['steps'] if 'run' in step}
        self.assertEqual({
            'cargo check --locked --all-targets': "matrix.duty == 'check and lint'",
            'cargo clippy --locked --workspace --all-targets -- -D warnings': "matrix.duty == 'check and lint'",
            '../../bin/ci-runner-prerequisites dpkg-dev': "matrix.duty == 'test'",
            'scripts/check-crates test --locked': "matrix.duty == 'test'",
            '../../bin/ci-runner-prerequisites nftables\n'
            '../../bin/ci-runner-prerequisites wireguard-tools\n': "matrix.duty == 'test'",
            'crates/firewall/scripts/netns-tests': "matrix.duty == 'test'",
        }, commands)
        runtimes = [step for step in agent['steps'] if step.get('uses', '').startswith(
            ('./.github/actions/php', 'actions/setup-node@', 'oven-sh/setup-bun@')
        )]
        self.assertEqual(3, len(runtimes))
        self.assertTrue(all(step['if'] == "matrix.duty == 'check and lint'" for step in runtimes))

        warm = workflow['agent-test-caches']
        self.assertEqual(warm['if'], "github.ref == 'refs/heads/main' && github.event_name == 'push'")
        self.assertNotIn('needs', warm)
        self.assertNotIn('continue-on-error', json.dumps(warm))
        self.assertNotIn('agent-test-caches', json.dumps(workflow['required']) + json.dumps(workflow['delivery']) + json.dumps(workflow['main-required']))
        cache = next(step for step in warm['steps'] if step.get('uses') == uses)
        self.assertEqual({'save': True}, cache['with'])
        # An entry with the exact key needs no build. Otherwise the job builds what the Rust agent job compiles and
        # runs no test. Clippy reuses the dependencies of `cargo check` and fresh checkouts rebuild workspace crates.
        build = warm['steps'][-1]
        self.assertLess(warm['steps'].index(cache), len(warm['steps']) - 1)
        self.assertEqual(build['if'], f"steps.{cache['id']}.outputs.cache-hit != 'true'")
        self.assertEqual('apps/agent', build['working-directory'])
        self.assertEqual([
            'cargo check --locked --all-targets',
            'scripts/check-crates test --locked --no-run',
            'cargo clean --locked --workspace',
        ], build['run'].splitlines())
        # The agent job's limit stays; the job on main alone may take the minutes of a build from nothing and its save.
        self.assertEqual(5, warm['timeout-minutes'])

    def test_agent_release_rehearses_delivery_even_on_cache_hits_and_only_main_warms_it(self):
        import yaml
        jobs = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']
        release = jobs['agent-release']
        self.assertEqual(jobs['agent']['if'], release['if'])
        self.assertEqual('changes', release['needs'])
        self.assertIn('agent-release', jobs['required']['needs'])
        uses = './.github/actions/agent-linux-delivery'
        self.assertIn({'uses': uses}, release['steps'])
        warm = jobs['agent-release-cache']
        self.assertEqual(jobs['agent-test-caches']['if'], warm['if'])
        self.assertIn({'uses': uses, 'with': {'warm-cache': 'true'}}, warm['steps'])
        self.assertFalse(any('agent-release-cache' in job.get('needs', []) for job in jobs.values()))

        action = yaml.safe_load((ROOT / uses / 'action.yml').read_text())
        self.assertEqual('false', action['inputs']['warm-cache']['default'])
        cache, build, clean = action['runs']['steps']
        self.assertEqual('./.github/actions/agent-cargo-cache', cache['uses'])
        self.assertEqual({'key-prefix': 'agent-release-ci-x86_64-unknown-linux-musl',
                          'save': '${{ inputs.warm-cache }}'}, cache['with'])
        miss = f"steps.{cache['id']}.outputs.cache-hit != 'true'"
        self.assertEqual(f"inputs.warm-cache != 'true' || {miss}", build['if'])
        self.assertEqual('apps/agent', build['working-directory'])
        self.assertEqual('scripts/build-delivery "$RUNNER_TEMP/agent-delivery" --commit "$GITHUB_SHA" '
                         '--target x86_64-unknown-linux-musl', build['run'].splitlines()[-1])
        self.assertEqual(f"inputs.warm-cache == 'true' && {miss}", clean['if'])
        self.assertEqual('cargo clean --locked --workspace --release --target x86_64-unknown-linux-musl', clean['run'])

    def test_the_merge_queue_run_is_the_one_run_on_the_tree_that_reaches_main(self):
        import yaml
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        workflow = yaml.safe_load(caller)
        # PyYAML reads the key `on` as True.
        self.assertIn('merge_group', workflow[True])
        self.assertIn("    if: always() && github.ref != 'refs/heads/main'", caller)
        plan = next(step for step in workflow['jobs']['changes']['steps'] if step.get('id') == 'plan')
        self.assertEqual('${{ github.event.merge_group.base_sha }}', plan['env']['QUEUE_BASE'])
        self.assertIn('elif [ "$GITHUB_EVENT_NAME" = merge_group ]; then', plan['run'])
        self.assertIn('BASE="$(python3 bin/ci-tree-receipt baseline)"', plan['run'])
        self.assertIn('args+=(--merge-group)', plan['run'])
        # A pull request no longer waits for main: its plan needs no delivered base and writes no delivery evidence.
        self.assertNotIn('PR delivery baseline', caller)
        self.assertNotIn('ci-tree-receipt record', caller)
        for name in ('SWAMP_API_KEY', 'SWAMP_SIGNIN_TOKEN'):
            self.assertIn("github.event_name == 'merge_group'", workflow['jobs']['swamp']['secrets'][name])
        for source in [caller, SOURCE]:
            self.assertIn('github.event.pull_request.base.sha || github.event.before', source)

    def test_migration_queue_plans_from_its_event_base(self):
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        changes = workflow['jobs']['changes']
        plan = next(step for step in changes['steps'] if step.get('id') == 'plan')
        base = 'a' * 40
        head = 'b' * 40
        target = 'refs/heads/feat/gateway-rust-migration'
        self.assertEqual(plan['env']['QUEUE_TARGET'], '${{ github.event.merge_group.base_ref }}')
        self.assertIn(f"github.event.merge_group.base_ref == '{target}'", changes['outputs']['proof_run'])
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / 'outputs'
            result = subprocess.run(
                ['bash', '-e', '-c', 'python3() { printf "%s\\n" "$@"; }; \n' + plan['run']],
                env={**os.environ, 'BASE': 'HEAD^', 'HEAD': head, 'MAIN': 'false',
                     'QUEUE_BASE': base, 'QUEUE_TARGET': target, 'GITHUB_EVENT_NAME': 'merge_group',
                     'GITHUB_OUTPUT': str(output)},
                capture_output=True, text=True, check=True,
            )
            self.assertEqual(output.read_text(), f'delivery_base={base}\n')
            self.assertEqual(result.stdout.splitlines()[1:7],
                             ['bin/ci-build-plan', '--base', base, '--head', head, '--merge-group'])
            self.assertNotIn('ci-tree-receipt', result.stdout)

    def test_main_promotes_the_verified_web_artifact_from_the_merge_queue_run(self):
        import yaml
        caller = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']
        publish = next(step for step in caller['web']['steps'] if step.get('id') == 'web-artifact')
        self.assertEqual(publish['if'], "github.event_name == 'merge_group'")
        self.assertEqual(publish['with']['name'], 'web-queue-${{ github.run_id }}-${{ github.run_attempt }}')
        stage = next(step for step in caller['changes']['steps'] if step.get('name') == 'Stage the verified web build for main')
        self.assertEqual(stage['if'], "steps.reuse.outputs.reuse == 'true'")
        self.assertEqual(stage['with']['name'], 'web-verified-${{ github.sha }}')
        steps = caller['main-required']['steps']
        prepare = next(step for step in steps if step.get('name') == 'Stage the Rust Gateway in the release archive')
        promote = next(step for step in steps if step.get('name') == 'Publish the verified Gateway release archive')
        self.assertLess(steps.index(prepare), steps.index(promote))
        self.assertEqual(promote['with']['name'], 'web-dist-${{ github.sha }}')
        self.assertTrue(promote['with']['include-hidden-files'])

    def test_release_archive_stages_only_the_matching_verified_rust_binary(self):
        import hashlib
        import os
        import tempfile

        import yaml

        jobs = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']
        step = next(step for step in jobs['main-required']['steps']
                    if step.get('name') == 'Stage the Rust Gateway in the release archive')
        with tempfile.TemporaryDirectory() as directory:
            rust = Path(directory) / 'rust-gateway'
            release = Path(directory) / 'gateway-release'
            rust.mkdir()
            release.mkdir()
            binary = rust / 'orbit-gateway-0.123.0-linux-x86_64'
            metadata = rust / 'rust-gateway-version.json'
            commit = 'a' * 40
            binary.write_bytes(b'gateway binary')
            metadata.write_text(json.dumps({
                'version': '0.123.0', 'target': 'x86_64-unknown-linux-musl', 'binary': binary.name, 'commit': commit,
            }))
            (rust / 'SHA256SUMS').write_text(''.join(
                f'{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n' for path in (binary, metadata)
            ))

            def stage(sha):
                return subprocess.run(['bash', '-ec', step['run']],
                                      env=os.environ | {'GITHUB_SHA': sha, 'RUNNER_TEMP': directory},
                                      capture_output=True, text=True, check=False)

            destination = release / '.orbit-gateway-rust'
            self.assertNotEqual(stage('b' * 40).returncode, 0)
            self.assertFalse(destination.exists())
            success = stage(commit)
            self.assertEqual(success.returncode, 0, success.stderr)
            self.assertEqual(destination.read_bytes(), binary.read_bytes())
            destination.unlink()
            binary.write_bytes(b'wrong binary')
            self.assertNotEqual(stage(commit).returncode, 0)
            self.assertFalse(destination.exists())

    def test_web_tests_gate_the_build_with_locked_browsers(self):
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        job = workflow['jobs']['web']
        self.assertEqual(('ubuntu-26.04', 12), (job['runs-on'], job['timeout-minutes']))
        steps = job['steps']
        commands = [step.get('run', '') for step in steps]
        required = [
            'bun install --frozen-lockfile',
            'bun run test:unit',
            'bun run test:browser',
            'bun run build && test -s dist/index.html && test -s dist/version.json',
        ]
        indexes = [commands.index(command) for command in required]
        self.assertEqual(indexes, sorted(indexes))
        # The browsers and their system libraries come from the shared action, between the install and the tests.
        browsers = steps.index({'uses': './.github/actions/web-browsers'})
        self.assertTrue(indexes[0] < browsers < indexes[1])
        publish = next(i for i, step in enumerate(steps) if step.get('id') == 'web-artifact')
        self.assertLess(indexes[-1], publish)
        for index in indexes:
            self.assertNotIn('if', steps[index])
            self.assertFalse(steps[index].get('continue-on-error', False))

    def test_web_installs_system_libraries_from_cached_packages_without_a_mirror(self):
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())['jobs']
        steps = yaml.safe_load((ROOT / '.github/actions/web-browsers/action.yml').read_text())['runs']['steps']
        setup = next(step for step in steps if step.get('id') == 'browser-downloads')
        self.assertIn('Dir::Cache::archives "/var/cache/orbit-playwright-apt"', setup['run'])
        self.assertIn('APT::Keep-Downloaded-Packages', setup['run'])
        cache = next(step for step in steps if step.get('name') == 'Cache browser downloads')
        self.assertEqual({'~/.cache/ms-playwright', '/var/cache/orbit-playwright-apt/*.deb'}, set(cache['with']['path'].splitlines()))
        key = cache['with']['key']
        for identity in ('runner.os', 'runner.arch', 'steps.browser-downloads.outputs.playwright', 'steps.browser-downloads.outputs.image'):
            self.assertIn(identity, key)
        # A miss starts from the newest entry of another image, then from the cache the Web job kept before: the same
        # paths, so GitHub matches it. A cold download of the whole set does not fit the job.
        newer, older = cache['with']['restore-keys'].splitlines()
        self.assertTrue(key.startswith(newer))
        self.assertEqual(older, newer.replace('web-browsers-v3-', 'web-browsers-v2-'))
        installer = steps[-1]
        self.assertEqual(installer['name'], 'Install test browsers and system libraries')
        self.assertNotIn('if', installer)
        run = installer['run']
        # Cached packages install with apt from the files, with no index refresh and no download; then the browsers
        # install alone. Otherwise the mirror path of before runs.
        self.assertIn('apt-get install --yes --no-install-recommends \\\n    --no-download "$archives"/*.deb', run)
        self.assertNotIn('apt-get update', run)
        self.assertNotIn('Dir::Cache::archives=', run)
        # Only an exact hit installs offline: an entry of another image can lack a library that this image needs.
        self.assertEqual(cache['id'], 'browser-cache')
        self.assertEqual(installer['env'], {'SAME_IMAGE': '${{ steps.browser-cache.outputs.cache-hit }}'})
        self.assertLess(run.index('[ "$SAME_IMAGE" = true ] || return 1'), run.index('apt-get install'))
        order = [run.index(text) for text in ('if offline; then', 'bunx playwright install --only-shell webkit chromium',
                                              'bunx playwright install --with-deps --only-shell webkit chromium', 'dpkg-query -W')]
        self.assertEqual(order, sorted(order))
        # After either path, only the installed versions stay, so the saved set is what one install on this image uses.
        self.assertIn('[ "$(dpkg-query -W -f=\'${Version}\' "$name:$arch" 2>/dev/null)" = "$version" ] || rm -f -- "$deb"', run)
        # The Web job and the job on main run the same steps, so main saves each cache under the key the others read.
        for job in ('web', 'web-test-caches'):
            uses = [step for step in workflow[job]['steps'] if step.get('uses') == './.github/actions/web-browsers']
            self.assertEqual(1, len(uses), job)
            self.assertNotIn('playwright install', json.dumps(workflow[job]))
        warm = workflow['web-test-caches']
        self.assertEqual(warm['if'], "github.ref == 'refs/heads/main' && github.event_name == 'push'")
        self.assertNotIn('needs', warm)
        self.assertNotIn('web-test-caches', json.dumps(workflow['required']) + json.dumps(workflow['delivery']) + json.dumps(workflow['main-required']))

    def test_slow_jobs_are_absent_from_required_ci(self):
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        self.assertNotIn('project-check', caller)
        self.assertNotIn('  native-plan:', SOURCE)
        self.assertNotIn('  native-tests:', SOURCE)

    def test_one_always_reporting_gate_requires_swamp_statically_and_waits_only_for_proof(self):
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        self.assertIn("name: ${{ github.ref == 'refs/heads/main' && 'PR required checks' || 'Required checks' }}", caller)
        block = caller.split('  required:\n', 1)[1]
        self.assertIn('    if: always()', block)
        jobs = block.split('needs: [', 1)[1].split(']', 1)[0].split(', ')
        self.assertIn('gateway-tests', jobs)
        self.assertIn('cli-tests', jobs)
        self.assertIn('sdk-tests', jobs)
        self.assertIn('swamp', jobs)
        self.assertNotIn('proof-run', jobs)
        self.assertIn('      actions: read', block)
        # No switch makes the proof report-only (ADR 0262).
        self.assertNotIn('BLOCKING', block)

    def proof_selected(self, context, key='PROOF_REQUIRED: '):
        """Evaluate the Required step's proof selection, a conjunction of `name == 'value'` terms, for one context."""
        import re
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        expression = caller.split('  required:\n', 1)[1].split(key + '${{ ', 1)[1].split(' }}', 1)[0]
        terms = [re.fullmatch(r"([a-z_.-]+(?:\.[A-Za-z_]+)*) == '([^']*)'", term.strip()) for term in expression.split('&&')]
        if key != 'PROOF_REQUIRED: ':
            terms = terms[:-1]  # the timeout's `275 || 2` tail
        self.assertTrue(all(terms), expression)
        return all(context[term[1]] == term[2] for term in terms)

    def test_the_execution_switch_selects_the_proof_for_required_checks(self):
        # The proof jobs start only with the switch on; Required must expect them under the same condition.
        selected_pr = {'github.event_name': 'pull_request', 'needs.changes.outputs.proof_run': 'true'}
        switched_off = self.proof_selected({**selected_pr, 'vars.ORBIT_PROOF_ENABLED': 'false'})
        self.assertFalse(switched_off)
        switched_on = self.proof_selected({**selected_pr, 'vars.ORBIT_PROOF_ENABLED': 'true'})
        self.assertTrue(switched_on)
        # Required keeps the proof's wait budget only while a proof can run.
        for switch in ('true', 'false'):
            self.assertEqual(self.proof_selected({**selected_pr, 'vars.ORBIT_PROOF_ENABLED': switch}, key='timeout-minutes: '),
                             switch == 'true')
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        for job in ('proof-eligibility', 'proof-run'):
            self.assertIn("vars.ORBIT_PROOF_ENABLED == 'true'", caller.split(f'\n  {job}:\n', 1)[1].split('\n    runs-on:', 1)[0])

    def test_proof_preflight_is_selected_hosted_bounded_and_outside_required_dependencies(self):
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        preflight = caller.split('  proof-eligibility:\n', 1)[1].split('  proof-run:\n', 1)[0]
        proof = caller.split('  proof-run:\n', 1)[1].split('  swamp:\n', 1)[0]
        required = caller.split('  required:\n', 1)[1].split('  delivery:\n', 1)[0]
        for condition in ("github.event_name == 'pull_request'", 'github.event.pull_request.head.repo.full_name == github.repository',
                          "needs.changes.outputs.proof_run == 'true'"):
            self.assertIn(condition, preflight)
            self.assertIn(condition, proof)
        for block in (preflight, proof):
            self.assertIn('    permissions:\n      contents: read\n      pull-requests: read', block)
            self.assertNotIn(': write', block)
        self.assertIn('runs-on: ubuntu-26.04', preflight)
        self.assertIn('timeout-minutes: 1', preflight)
        self.assertIn('    needs: changes', preflight)
        self.assertIn('ref: ${{ github.sha }}', preflight)
        self.assertIn('persist-credentials: false', preflight)
        self.assertNotIn('orbit proof:run', preflight)
        self.assertIn('needs: [changes, proof-eligibility]', proof)
        self.assertIn("needs.proof-eligibility.outputs.eligible == 'true'", proof)
        self.assertIn("PROOF_CHECK_ELIGIBILITY: 'true'", proof)
        self.assertIn('bin/ci-proof-eligibility', proof)
        self.assertNotIn('proof-eligibility', required.split('needs: [', 1)[1].split(']', 1)[0])
        outside = (ROOT / '.github/workflows/proof-outside.yml').read_text()
        self.assertNotIn('PROOF_CHECK_ELIGIBILITY', outside)
        self.assertIn('ref: ${{ github.sha }}', outside)
        self.assertIn('pull_request_target:', outside)

    def test_pr_proof_runs_from_the_merge_base_to_its_head(self):
        import yaml
        workflow = yaml.safe_load((ROOT / '.github/workflows/ci.yml').read_text())
        step, = [step for step in workflow['jobs']['proof-run']['steps'] if step.get('run') == 'python3 -I bin/ci-proof-run']
        self.assertEqual(step['env']['PROOF_BASE'], '${{ needs.changes.outputs.proof_base }}')
        self.assertEqual(step['env']['PROOF_SHA'], '${{ github.event.pull_request.head.sha }}')
        changes = workflow['jobs']['changes']
        self.assertEqual(changes['outputs']['proof_base'], '${{ steps.plan.outputs.proof_base }}')
        plan, = [step for step in changes['steps'] if step.get('id') == 'plan']
        self.assertIn('echo "proof_base=$(git merge-base "$BASE" "$HEAD")" >> "$GITHUB_OUTPUT"', plan['run'])

    def test_proof_admission_requires_explicit_enablement(self):
        import yaml
        for filename, jobs in [('ci.yml', ('proof-eligibility', 'proof-run')),
                               ('proof-outside.yml', ('proof-run',))]:
            workflow = yaml.safe_load((ROOT / '.github/workflows' / filename).read_text())
            for job in jobs:
                condition = workflow['jobs'][job]['if']
                self.assertTrue(condition.startswith("vars.ORBIT_PROOF_ENABLED == 'true' && "),
                                (filename, job, condition))
                self.assertNotIn('||', condition)

    def test_units_use_one_pool_job_with_deno_parallelism(self):
        block = SOURCE.split('\n  tests:\n')[1]
        self.assertNotIn('  test-shards:', SOURCE)
        self.assertNotIn('matrix:', block)
        self.assertNotIn('needs:', block)
        self.assertNotIn('continue-on-error', block)
        self.assertIn('DENO_JOBS: "4"', block)
        self.assertIn("deno test --parallel -A extensions/behaviors/operations", block)

    def test_self_hosted_php_is_verified_from_the_repository_root(self):
        action = (ROOT / '.github/actions/php/action.yml').read_text()
        installer, verifier = action.split('    - name: Verify the managed runner PHP build')
        self.assertIn("if: runner.environment != 'self-hosted'", installer)
        self.assertIn("if: runner.environment == 'self-hosted'", verifier)
        self.assertIn('working-directory: ${{ github.workspace }}', verifier)
        self.assertIn('python3 bin/php-build verify --profile ci-runner', verifier)

    def test_managed_tools_match_the_hosted_job_pins(self):
        import re
        setup = (ROOT / 'tools/ci-runners/setup.sh').read_text()
        for variable, workflow, key in [('BUN_VERSION', 'ci.yml', 'bun-version'),
                                         ('DENO_VERSION', 'swamp-shape.yml', 'deno-version')]:
            version = re.search(r'^' + variable + r'=(.+)$', setup, re.M).group(1)
            self.assertEqual(set(re.findall(key + r': v?([\d.]+)',
                             (ROOT / '.github/workflows' / workflow).read_text())), {version})

    def test_swamp_runs_hosted_and_proof_still_guards_forks(self):
        tests = SOURCE.split('\n  tests:\n', 1)[1]
        self.assertIn('runs-on: ubuntu-26.04', tests)
        self.assertNotIn('ORBIT_SABRE_RUNNER', SOURCE)
        for command in ('sudo -n true', 'docker info', 'shivammathur/setup-php'):
            self.assertNotIn(command, tests)
        caller = (ROOT / '.github/workflows/ci.yml').read_text()
        proof = caller.split('  proof-run:\n', 1)[1].split('  swamp:\n', 1)[0]
        self.assertIn("github.event_name == 'pull_request'", proof)
        self.assertIn('github.event.pull_request.head.repo.full_name == github.repository', proof)
        self.assertIn('cancel-in-progress: true', proof)
        self.assertIn('PROOF_RECEIPT:', proof)
        self.assertIn('if: always()', proof)
        self.assertNotIn('not_run_capacity', caller)
        self.assertNotIn('PROOF_REPORT_ONLY', proof)
        for name in ('docs', 'web', 'api-reference', 'gateway-tests', 'cli-tests'):
            block = re.search(r'^  ' + re.escape(name) + r':\n(.*?)(?=^  [\w-]+:|\Z)', caller, re.M | re.S).group(1)
            self.assertIn('runs-on: ubuntu-26.04', block)
        self.assertIn('runs-on: ubuntu-26.04', SOURCE.split('\n  validate:\n', 1)[1])

if __name__ == '__main__':
    unittest.main()
