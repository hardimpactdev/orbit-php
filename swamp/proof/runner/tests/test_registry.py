"""The step registry (registry.py): every step declares itself where it is written, so no shared list names every step.
These checks fail when a declaration, a docs row or a cases file's step is missing (docs/reference/verification-cases.mdx#steps)."""
import re
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fleet
import registry
import spec
import steps

PROOF = Path(__file__).resolve().parents[2]
ROOT = PROOF.parents[1]


class RegistryTest(unittest.TestCase):
    def test_every_cases_file_loads_with_registered_steps(self):
        files = sorted(PROOF.glob('*/*.cases.yaml'))
        self.assertTrue(files)
        for path in files:
            with self.subTest(file=path.relative_to(PROOF)):
                spec.load(path, PROOF / 'batches.yaml')

    def test_a_batch_setup_step_without_a_declaration_fails_the_load(self):
        item = registry.STEPS.pop('metrics_fixture')
        try:
            with self.assertRaisesRegex(spec.SpecError, 'metrics_fixture'):
                spec.load(PROOF / 'metrics/credentials.cases.yaml', PROOF / 'batches.yaml')
            # A shared batch's setup (dual-stack's ipv6_addresses) is checked the same way.
            shared = registry.STEPS.pop('ipv6_addresses')
            try:
                with self.assertRaisesRegex(spec.SpecError, 'ipv6_addresses'):
                    spec.load(PROOF / 'firewall/allow.cases.yaml', PROOF / 'batches.yaml')
            finally:
                registry.STEPS['ipv6_addresses'] = shared
        finally:
            registry.STEPS['metrics_fixture'] = item

    def test_the_docs_steps_section_names_every_step(self):
        text = subprocess.check_output([sys.executable, ROOT / 'bin/docs-proof-tables'], text=True)
        section = text[text.index('\n## Steps\n'):text.index('\n## Batches and concurrency\n')]
        named = set(re.findall(r'`([a-z0-9_]+)`', section))
        self.assertEqual(sorted(set(registry.table()) - named), [], 'add a row for each step to its operation file in docs/proof-tables/')

    def test_every_step_has_a_function_or_is_declared_unbuilt(self):
        for name, item in registry.table().items():
            with self.subTest(step=name):
                self.assertTrue(item.function is None or callable(item.function))
                self.assertTrue(callable(steps.FUNCTIONS[name]))

    def test_a_name_declared_twice_fails(self):
        with self.assertRaisesRegex(registry.RegistryError, 'declared twice'):
            registry.register('cli', None, ('act',))

    def test_a_declaration_checks_its_lock_phases_and_expand(self):
        for kwargs, message in ((dict(lock='alone'), 'lock'), (dict(phases=()), 'phases'), (dict(expand=('x',)), 'expand')):
            with self.subTest(kwargs=kwargs), self.assertRaisesRegex(registry.RegistryError, message):
                registry.register('registry_test_bad', None, **{'phases': ('act',), **kwargs})
        self.assertNotIn('registry_test_bad', registry.STEPS)

    def test_functions_read_a_step_declared_after_steps_loaded(self):
        @registry.step('registry_test_late', ('act',), {'on'})
        def late(run, args):
            return []
        try:
            self.assertIs(steps.FUNCTIONS['registry_test_late'], late)
            self.assertIn('registry_test_late', spec.STEPS)
        finally:
            del registry.STEPS['registry_test_late']
        with self.assertRaises(KeyError):
            steps.FUNCTIONS['registry_test_late']

    def test_an_unbuilt_step_raises_not_built(self):
        unbuilt = [name for name, item in registry.table().items() if item.function is None]
        self.assertIn('clone_fleet', unbuilt)
        with self.assertRaises(steps.NotBuilt):
            steps.FUNCTIONS['clone_fleet'](None, {})

    def test_rust_families_are_the_union_of_the_cases_files(self):
        self.assertEqual(fleet.RUST_FAMILIES, (
            'analytics', 'conn', 'database', 'database_import', 'database_server', 'database_user',
            'instance', 'metrics', 'project', 'websocket',
        ))


if __name__ == '__main__':
    unittest.main()
