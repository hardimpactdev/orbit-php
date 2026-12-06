"""Populate a labelled pre-migration checkout with public source on app-dev."""
import re
import shlex

import registry
from steps import Infra, env_host_fixture

from step_ops.process_destroy import gateway_rows, process_id


@registry.step('historical_migration_checkout', ('setup',), {'project', 'name', 'save'}, {'layout'}, lock='global')
def historical_migration_checkout(run, args):
    """Use a Project's existing default and a cloned public checkout, as an older Orbit would have left."""
    project = process_id(args['project'])
    label = args['name']
    layout = args.get('layout', 'ordinary')
    if not isinstance(label, str) or not re.fullmatch(r'[a-z]+', label) or layout not in ('ordinary', 'monorepo'):
        raise Infra('historical_migration_checkout: expected a proof label and an ordinary or monorepo checkout')
    answer = run.fleet.api({'method': 'GET', 'path': f'/api/v1/projects/{project}', 'headers': {},
                            'body': None, 'follow': None, 'seconds': 30})
    info = (answer.get('body') or {}).get('data') or {}
    origin, branch = info.get('repository_url'), info.get('default_branch')
    if (answer.get('status') != 200 or info.get('slug') != 'webtest'
            or not isinstance(origin, str) or not re.fullmatch(r'https://github\.com/laravel/laravel(?:\.git)?', origin)
            or not isinstance(branch, str) or not re.fullmatch(r'[a-zA-Z0-9][a-zA-Z0-9._/-]*', branch)):
        raise Infra('historical_migration_checkout: expected the seeded public Laravel webtest Project')
    save = args['save']
    if not isinstance(save, dict) or set(save) != {'instance'} or not isinstance(save['instance'], str):
        raise Infra('historical_migration_checkout: save maps instance to a variable')
    name = save['instance']
    run.env_project = project
    failures = env_host_fixture(run, {'name': label, 'save': name, 'laravel': True})
    if failures:
        return failures
    path = run.names[name + '.path']
    if not re.fullmatch(r'/home/orbit/proof-env-[a-f0-9]{8}-[a-z]+', path):
        raise Infra('historical_migration_checkout: checkout is outside the proof namespace')
    done = run.fleet.sh('app-dev', shlex.join(['runuser', '-u', 'orbit', '--', 'git', 'clone', '--branch', branch,
                                              '--single-branch', '--', origin, path]), timeout=120)
    if done.returncode:
        raise Infra(f'historical_migration_checkout: cloning the public source failed (exit {done.returncode})')
    done = run.fleet.sh('app-dev', shlex.join(['runuser', '-u', 'orbit', '--', 'git', '-C', path, 'branch', '-M', 'main']))
    if done.returncode:
        raise Infra('historical_migration_checkout: matching the historical branch failed')
    if layout == 'monorepo':
        # This is public repo source only. The product still renders the guest .env.
        script = ('cd "$1"; mkdir -p apps/web; '
                  'git ls-tree -z --name-only HEAD | xargs -0 -I@ mv -- @ apps/web/; '
                  'git add -A; git -c user.email=proof@example.test -c user.name="Orbit proof" commit -qm "Nested proof application"')
        argv = ['runuser', '-u', 'orbit', '--', 'sh', '-ec', script, 'sh', path]
        done = run.fleet.sh('app-dev', shlex.join(argv), timeout=30)
        if done.returncode:
            raise Infra('historical_migration_checkout: preparing the nested public source failed')
        instance = process_id(run.names[name])
        changed = gateway_rows(run, f"UPDATE instances SET root='apps/web/public' WHERE id={instance} AND checkout_path='{path}' RETURNING id")
        if changed != [{'id': instance}]:
            raise Infra('historical_migration_checkout: expected its own checkout record')
    return []
