"""SMTP and outside Mailpit faults for the development mail proof."""
import json
import secrets
import shlex

import registry
from steps import Infra, nodes_of

from step_ops.instance_fixture import guest_command
from step_ops.process_destroy import owned_process, process_id

SMTP_SCRIPT = r"""
import smtplib
import sys
from email.message import EmailMessage

port, subject, action = sys.argv[1:]
with smtplib.SMTP('127.0.0.1', int(port), timeout=8) as smtp:
    if action == 'send':
        message = EmailMessage()
        message['From'] = 'runner@example.test'
        message['To'] = 'mailpit@example.test'
        message['Subject'] = subject
        message.set_content('Orbit proof fixture')
        smtp.send_message(message)
    elif smtp.noop()[0] != 250:
        sys.exit(1)
"""


@registry.step('mailpit_smtp', ('setup', 'expect'), {'instance', 'port'}, {'save'})
def mailpit_smtp(run, args):
    """Check SMTP on the guest loopback or deliver one distinct proof message."""
    port = args['port']
    if port not in (1025, 2525):
        raise Infra('mailpit_smtp: expected one of the two Orbit mail ports')
    save = (args.get('save') or {}).get('subject')
    subject = 'orbit-proof-' + secrets.token_hex(8) if save else ''
    done = guest_command(run, args['instance'], ['python3', '-I', '-c', SMTP_SCRIPT, str(port), subject,
                                                  'send' if save else 'probe'], check=False)
    if done.returncode:
        return [f'mailpit_smtp: port {port} did not accept SMTP']
    if save:
        run.names[save] = subject
    return []


@registry.step('mailpit_inbox', ('expect',), {'on', 'subject'}, lock='read', names_node=True)
def mailpit_inbox(run, args):
    """The product Mailpit fixture publishes its API only on the Node loopback at port 18025."""
    node = nodes_of(run, 'mailpit_inbox', args['on'])[0]
    subject = args['subject']
    if not isinstance(subject, str) or not subject.startswith('orbit-proof-'):
        raise Infra('mailpit_inbox: expected a saved proof subject')
    script = ('import json,sys,urllib.parse,urllib.request; '
              'query=urllib.parse.urlencode({"query":"subject:"+sys.argv[1]}); '
              'answer=json.load(urllib.request.urlopen("http://127.0.0.1:18025/api/v1/search?"+query, timeout=5)); '
              'sys.exit(not any(m.get("Subject")==sys.argv[1] for m in answer.get("messages",[])))')
    for _ in range(10):
        done = run.fleet.sh(node, shlex.join(['python3', '-I', '-c', script, subject]), timeout=8)
        if not done.returncode:
            return []
        run.sleep(0.5)
    return ['mailpit_inbox: the proof subject did not arrive']


@registry.step('mailpit_dnat_fault', ('setup', 'act'), {'on', 'process', 'action'}, lock='global', names_node=True)
def mailpit_dnat_fault(run, args):
    """Remove and restore the exact Docker DNAT rule of the disposable proof Mailpit container."""
    node = nodes_of(run, 'mailpit_dnat_fault', args['on'])[0]
    pid = process_id(args['process'])
    name = 'mailpit'
    rows = owned_process(run, node, pid, name)
    if rows['runtime'] != 'docker':
        raise Infra('mailpit_dnat_fault: expected the fixture Docker Process')
    action = args['action']
    key = node, pid
    held = run.__dict__.setdefault('mailpit_rules', {})
    if action == 'install' and key not in held:
        container = f'orbit-process-{pid}-{name}'
        script = ('import json,shlex,subprocess,sys\n'
                  'inspect=subprocess.check_output(["docker","inspect","-f","{{json .NetworkSettings.Networks}}",sys.argv[1]])\n'
                  'targets={v["IPAddress"]+":1025" for v in json.loads(inspect).values() if v["IPAddress"]}\n'
                  'lines=subprocess.check_output(["iptables","-t","nat","-S","DOCKER"],text=True).splitlines()\n'
                  'rules=[shlex.split(line)[2:] for line in lines if line.startswith("-A DOCKER ")]\n'
                  'def has(rule,key,value):\n'
                  '    return key in rule and rule[rule.index(key)+1] in value\n'
                  'matches=[(i,r) for i,r in enumerate(rules,1) if has(r,"--dport",{"1025"}) and has(r,"--to-destination",targets)]\n'
                  'if len(matches)!=1: sys.exit(1)\n'
                  'i,rule=matches[0]\n'
                  'subprocess.run(["iptables","-w","-t","nat","-D","DOCKER",*rule],check=True)\n'
                  'print(json.dumps([i,rule]))')
        done = run.fleet.sh(node, shlex.join(['python3', '-I', '-c', script, container]))
        if done.returncode:
            raise Infra('mailpit_dnat_fault: fixture did not have one exact Docker SMTP translation')
        held[key] = json.loads(done.stdout)
    elif action == 'clear' and key in held:
        index, rule = held[key]
        done = run.fleet.sh(node, shlex.join(['iptables', '-w', '-t', 'nat', '-I', 'DOCKER', str(index), *rule]))
        if done.returncode:
            raise Infra('mailpit_dnat_fault: could not restore the Docker SMTP translation')
        del held[key]
    else:
        raise Infra('mailpit_dnat_fault: expected install on a new fault or clear on an installed fault')
    return []


@registry.step('mailpit_reserved_config_fixture', ('setup',), {'instance'})
def mailpit_reserved_config_fixture(run, args):
    """Exercise an otherwise unreachable config knob in a separate Gateway PHP process."""
    from fleet import NODE_CHECKOUT

    instance = process_id(args['instance'])
    script = r"""
require 'vendor/autoload.php';
$app = require 'bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
config()->set('instances.mailpit.port', 5173);
$instance = App\Models\Instance::query()->findOrFail((int) $argv[1]);
try {
    app(App\Domain\Instances\DevelopmentMail::class)->forInstance($instance);
} catch (App\Domain\Shared\ResourceOperationException $error) {
    echo $error->errorCode;
    exit(0);
}
exit(1);
"""
    command = 'cd ' + shlex.quote(NODE_CHECKOUT + '/apps/gateway') + ' && exec ' + shlex.join([
        'runuser', '-u', 'orbit', '--', 'php', '-r', script, '--', str(instance),
    ])
    done = run.fleet.sh('gateway', command, timeout=30)
    if done.returncode or done.stdout.strip() != 'instance.dev_band_reserved':
        return ['mailpit_reserved_config_fixture: the reserved Mailpit port was not refused']
    return []
