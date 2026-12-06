"""Read back the direct endpoint and the custom proxy during Process restart proofs."""
import shlex

import registry
from steps import Infra, nodes_of


@registry.step('http_probe', ('setup', 'expect'), {'from', 'url', 'contains'}, lock='read')
def http_probe(run, args):
    """Read an HTTP endpoint from a fleet Node and check its response body."""
    node = nodes_of(run, 'http_probe', args['from'])[0]
    url = str(args['url'])
    if not url.startswith(('http://', 'https://')):
        raise Infra(f'http_probe: not an HTTP URL: {url}')
    argv = ['curl', '--fail', '--silent', '--show-error', '--noproxy', '*',
            '--max-time', '10', '--retry', '3', '--retry-connrefused', '--', url]
    done = run.fleet.sh(node, shlex.join(argv), timeout=55)
    if done.returncode:
        return [f'http_probe {node} {url}: curl exit {done.returncode}']
    if str(args['contains']) not in done.stdout:
        return [f'http_probe {node} {url}: response did not contain the expected text']
    return []
