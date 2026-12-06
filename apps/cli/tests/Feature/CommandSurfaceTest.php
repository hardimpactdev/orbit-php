<?php

declare(strict_types=1);

use App\Commands\GatewayCommand;
use App\Commands\Schedules\ListSchedulesCommand;
use App\Commands\Schedules\RunScheduleCommand;
use App\Data\GatewayProfile;
use App\Repositories\GatewayConfigRepository;
use App\Services\Extensions\GatewayExtensionState;
use App\Support\CommandVocabulary;
use App\Support\ExtensionCommandVisibility;
use App\Support\GatedExtensionCommand;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Filesystem\Filesystem;
use Illuminate\Support\Facades\Artisan;
use Illuminate\Support\Str;
use Orbit\Sdk\GatewayConnector;
use Orbit\Sdk\Requests\Instances\CompleteInstanceRequest;
use Orbit\Sdk\Requests\Instances\RestoreInstanceRequest;
use Orbit\Sdk\Requests\Instances\ShowInstanceRequest;
use Orbit\Sdk\Requests\Instances\UnregisterInstanceRequest;
use Orbit\Sdk\Requests\Instances\UpdateInstanceMailRequest;
use Orbit\Sdk\Requests\Operations\ShowOperationRequest;
use Orbit\Sdk\Requests\Realtime\ShowRealtimeRequest;
use Orbit\Sdk\Responses\Operations\OperationResponse;
use Saloon\Http\Faking\MockClient;
use Saloon\Http\Faking\MockResponse;
use Saloon\Http\Request;
use Symfony\Component\Console\Command\Command;
use Symfony\Component\Console\Input\StringInput;
use Symfony\Component\Console\Output\BufferedOutput;

function replaceCommandSurfaceHome(string $home): void
{
    config()->set('orbit.home', $home);
    app()->forgetInstance(GatewayConfigRepository::class);
    GatewayExtensionState::reset();
}

beforeEach(function (): void {
    $this->callerOrbitHome = rtrim((string) config('orbit.home'), '/');
    $this->orbitHome = sys_get_temp_dir().'/orbit-cli-command-surface-'.Str::uuid();
    replaceCommandSurfaceHome($this->orbitHome);
});

afterEach(function (): void {
    if ($this->orbitHome !== $this->callerOrbitHome) {
        new Filesystem()->deleteDirectory($this->orbitHome);
    }
    config()->set('orbit.home', $this->callerOrbitHome);
    app()->forgetInstance(GatewayConfigRepository::class);
    GatewayExtensionState::reset();
});

it('exposes only the implemented Orbit product commands', function (): void {
    $visibleCommands = ExtensionCommandVisibility::duringListing(static fn (): array => collect(app(Kernel::class)->all())
        ->reject(static fn (Command $command): bool => $command->isHidden())
        ->keys()
        ->sort()
        ->values()
        ->all());

    expect($visibleCommands)->toBe([
        'activity:list',
        'activity:show',
        'analytics:credentials',
        'analytics:update',
        'cluster:activate',
        'cluster:create',
        'cluster:deactivate',
        'cluster:destroy',
        'cluster:list',
        'cluster:node:add',
        'cluster:node:remove',
        'cluster:router:set',
        'cluster:router:unset',
        'cluster:show',
        'cluster:update',
        'database:create',
        'database:describe',
        'database:destroy',
        'database:import',
        'database:list',
        'database:query',
        'database:schema',
        'database:server:create',
        'database:server:destroy',
        'database:server:list',
        'database:server:show',
        'database:server:update',
        'database:show',
        'database:tables',
        'database:update',
        'database:user:create',
        'database:user:list',
        'dns:resolve',
        'doctor',
        'env:import',
        'env:sync',
        'env:update',
        'extension:disable',
        'extension:enable',
        'extension:list',
        'firewall:allow',
        'firewall:deny',
        'firewall:list',
        'firewall:remove',
        'gateway:add',
        'gateway:auto-release:disable',
        'gateway:auto-release:enable',
        'gateway:auto-release:resume',
        'gateway:auto-release:status',
        'gateway:release:deploy',
        'gateway:release:list',
        'gateway:release:rollback',
        'gateway:release:show',
        'gateway:remove',
        'gateway:status',
        'gateway:trust',
        'gateway:use',
        'github:app:destroy',
        'github:app:install',
        'github:app:show',
        'github:app:sync',
        'instance:analytics:disable',
        'instance:analytics:enable',
        'instance:analytics:show',
        'instance:auto-deploy:disable',
        'instance:auto-deploy:enable',
        'instance:clone',
        'instance:complete',
        'instance:create',
        'instance:database:add',
        'instance:database:remove',
        'instance:deploy',
        'instance:deploy-step:create',
        'instance:deploy-step:destroy',
        'instance:deploy-step:list',
        'instance:deploy-step:update',
        'instance:deploy:automatic:resolve',
        'instance:deployment:list',
        'instance:deployment:show',
        'instance:destroy',
        'instance:list',
        'instance:logs',
        'instance:mail:update',
        'instance:migrate',
        'instance:node-service:attach',
        'instance:node-service:detach',
        'instance:node-service:list',
        'instance:register',
        'instance:release:list',
        'instance:rename',
        'instance:restore',
        'instance:rollback',
        'instance:server:switch',
        'instance:setup',
        'instance:setup-step:create',
        'instance:setup-step:destroy',
        'instance:setup-step:list',
        'instance:setup-step:update',
        'instance:show',
        'instance:sleep',
        'instance:teardown-step:create',
        'instance:teardown-step:destroy',
        'instance:teardown-step:list',
        'instance:teardown-step:update',
        'instance:transfer',
        'instance:unregister',
        'instance:update',
        'instance:wake',
        'instance:websocket:add',
        'instance:websocket:remove',
        'metrics:credentials',
        'metrics:disable',
        'metrics:enable',
        'metrics:exporter:disable',
        'metrics:exporter:enable',
        'metrics:status',
        'node:access:add',
        'node:access:remove',
        'node:add',
        'node:converge',
        'node:list',
        'node:metrics',
        'node:remove',
        'node:role:add',
        'node:role:list',
        'node:role:relocate',
        'node:role:remove',
        'node:show',
        'node:update',
        'node:wireguard-key',
        'operation:cancel',
        'operation:list',
        'operation:show',
        'process:artifact:set',
        'process:artifact:unset',
        'process:create',
        'process:destroy',
        'process:list',
        'process:logs',
        'process:restart',
        'process:show',
        'process:start',
        'process:stop',
        'process:update',
        'process:upgrade',
        'profile',
        'project:create',
        'project:destroy',
        'project:dev-deploy-step:create',
        'project:dev-deploy-step:destroy',
        'project:dev-deploy-step:list',
        'project:dev-deploy-step:update',
        'project:list',
        'project:maintenance:disable',
        'project:maintenance:enable',
        'project:maintenance:inspect',
        'project:review-and-merge:disable',
        'project:review-and-merge:enable',
        'project:show',
        'project:update',
        'realtime:logs',
        'realtime:show',
        'route:create',
        'route:destroy',
        'route:list',
        'route:show',
        'route:target:set',
        'route:target:unset',
        'route:update',
        'schedule:create',
        'schedule:destroy',
        'schedule:disable',
        'schedule:enable',
        'schedule:list',
        'schedule:logs',
        'schedule:run',
        'schedule:show',
        'schedule:update',
        'self-update',
        'task:status',
        'tool:adopt',
        'tool:apt-repository-add',
        'tool:apt-repository-list',
        'tool:apt-repository-remove',
        'tool:apt-repository-show',
        'tool:converge',
        'tool:install',
        'tool:list',
        'tool:manager:list',
        'tool:mode',
        'tool:mode:set',
        'tool:remove',
        'tool:scan',
        'tool:show',
        'tool:update',
        'websocket:app:create',
        'websocket:app:destroy',
        'websocket:app:list',
        'websocket:app:rotate',
        'websocket:app:show',
        'websocket:operation:show',
        'websocket:sync',
    ]);
});

describe('command vocabulary', function (): void {
    it('rejects a command whose last segment is outside the vocabulary and family-specific actions', function (): void {
        expect(CommandVocabulary::allowsCommand('project:create'))->toBeTrue();
        expect(CommandVocabulary::allowsCommand('instance:clone'))->toBeTrue();
        expect(CommandVocabulary::allowsCommand('instance:transfer'))->toBeTrue();
        expect(CommandVocabulary::allowsCommand('node:update'))->toBeTrue();
        expect(CommandVocabulary::allowsCommand('doctor'))->toBeTrue();
        expect(CommandVocabulary::allowsCommand('profile'))->toBeTrue();
        expect(CommandVocabulary::allowsCommand('workspace:new'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('workspace:php'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('instance:deployment-config'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('instance:prepare-deployment'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('app:new'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('app:frobnicate'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('cluster:attach'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('internal:database-local'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('internal:database-query-local'))->toBeFalse();
        expect(CommandVocabulary::allowsCommand('internal:frobnicate'))->toBeFalse();
    });

    it('accepts every registered Orbit command last segment', function (): void {
        foreach (orbitProductCommandNames() as $name) {
            expect(CommandVocabulary::allowsCommand($name))->toBeTrue();
        }
    });

    it('rejects a named Gateway API route that matches a CLI family without a command', function (): void {
        $commands = ['project:create', 'metrics:enable', 'metrics:status'];

        expect(CommandVocabulary::routeRequiresMatchingCommand('metrics:list', $commands))->toBeTrue();
        expect($commands)->not->toContain('metrics:list');
        expect(CommandVocabulary::routeRequiresMatchingCommand('schedule:complete', $commands))->toBeFalse();
        expect(CommandVocabulary::routeRequiresMatchingCommand('instance:deploy:automatic', ['instance:deploy']))->toBeFalse();
        expect(CommandVocabulary::routeRequiresMatchingCommand('instance:deployment-config:show', $commands))->toBeFalse();
    });

    it('requires a matching command for every named Gateway API route that matches a CLI family', function (): void {
        $commands = orbitProductCommandNames();
        $contents = implode("\n", array_map(
            file_get_contents(...),
            glob(base_path('../gateway/routes/api/*.php')) ?: [],
        ));

        expect($contents)->toBeString();

        $routes = CommandVocabulary::namedRoutesFromApiFile($contents);

        expect($routes)->not->toBeEmpty();

        foreach ($routes as $route) {
            if (CommandVocabulary::routeRequiresMatchingCommand($route, $commands)) {
                expect($commands)->toContain($route);
            }
        }
    });

    it('documents every vocabulary verb family-specific action and noun-ending command', function (): void {
        $page = cli_command_vocabulary_page();

        foreach (CommandVocabulary::VERBS as $verb) {
            expect($page)->toContain('`'.$verb.'`');
        }

        $documentedActions = cli_command_vocabulary_rows($page, '## Family-specific actions');
        $vocabularyActions = array_map(static function (array $actions): array {
            sort($actions);

            return $actions;
        }, CommandVocabulary::familyActions());

        ksort($documentedActions);
        ksort($vocabularyActions);

        expect($documentedActions)->toBe($vocabularyActions)
            ->and(array_keys(cli_command_vocabulary_rows($page, '## Noun-ending commands')))
            ->toEqualCanonicalizing(CommandVocabulary::nounEndingCommands());
    });

    it('documents only commands the CLI registers', function (): void {
        $page = cli_command_vocabulary_page();
        $commands = orbitProductCommandNames();

        foreach (cli_command_vocabulary_rows($page, '## Family-specific actions') as $family => $actions) {
            foreach ($actions as $action) {
                expect(collect($commands)->contains(static fn (string $name): bool => CommandVocabulary::family($name) === $family
                    && CommandVocabulary::lastSegment($name) === $action))
                    ->toBeTrue("The vocabulary page documents {$family} {$action}, but no command has it.");
            }
        }

        foreach (array_keys(cli_command_vocabulary_rows($page, '## Noun-ending commands')) as $command) {
            expect($commands)->toContain($command);
        }

        expect(preg_match('/^(.+) are one-segment commands\./m', $page, $matches))->toBe(1);
        preg_match_all('/`([^`]+)`/', $matches[1], $oneSegment);

        expect($oneSegment[1])->toEqualCanonicalizing(array_values(array_filter(
            $commands,
            static fn (string $name): bool => ! str_contains($name, ':'),
        )));
    });
});

describe('command reference', function (): void {
    it('documents every product command on a docs/cli page', function (): void {
        $pages = cli_reference_pages();
        $undocumented = array_values(array_diff(array_keys(cli_reference_commands()), array_keys($pages)));

        expect($undocumented)->toBe([], 'Add a docs/cli/<family>/<command>.mdx page titled `orbit <command>` for: '.implode(', ', $undocumented));
    });

    it('documents every argument and option on the command page', function (): void {
        $pages = cli_reference_pages();
        $gaps = [];

        foreach (cli_reference_commands() as $name => $command) {
            $page = $pages[$name] ?? null;
            if ($page === null) {
                continue;
            }

            $definition = $command->getNativeDefinition();
            foreach ($definition->getArguments() as $argument) {
                if (preg_match('/[`<\[]'.preg_quote($argument->getName(), '/').'[`>\].=]/', $page) !== 1) {
                    $gaps[] = "{$name} argument {$argument->getName()}";
                }
            }
            foreach ($definition->getOptions() as $option) {
                if ($option->getName() === 'json') {
                    continue;
                }
                if (preg_match('/--'.preg_quote($option->getName(), '/').'(?![a-z0-9-])/', $page) !== 1) {
                    $gaps[] = "{$name} option --{$option->getName()}";
                }
            }
        }

        expect($gaps)->toBe([], 'Document these on the command page under docs/cli: '.implode(', ', $gaps));
    });
});

it('rejects each replaced App Cluster and Route lifecycle name as an unknown command', function (string $command): void {
    $output = new BufferedOutput;
    $status = app(Kernel::class)->handle(new StringInput($command), $output);

    expect(collect(app(Kernel::class)->all())->keys()->all())
        ->not->toContain($command)
        ->and($status)
        ->toBe(Command::FAILURE)
        ->and(trim($output->fetch()))
        ->toContain(sprintf('Command "%s" is not defined.', $command));
})->with([
    'app:new',
    'app:remove',
    'cluster:new',
    'cluster:remove',
    'cluster:node:attach',
    'cluster:node:detach',
    'cluster:router:clear',
    'route:new',
    'route:remove',
    'route:target:clear',
]);

it('rejects the retired internal database query local command name', function (): void {
    $output = new BufferedOutput;
    $status = app(Kernel::class)->handle(new StringInput('internal:database-query-local'), $output);

    expect(collect(app(Kernel::class)->all())->keys()->all())
        ->not->toContain('internal:database-query-local')
        ->and($status)
        ->toBe(Command::FAILURE)
        ->and(trim($output->fetch()))
        ->toContain('Command "internal:database-query-local" is not defined.');
});

it('hides optional command families when Gateway extension state is unknown', function (): void {
    $visibleCommands = ExtensionCommandVisibility::duringListing(static fn (): array => collect(app(Kernel::class)->all())
        ->filter(static fn (Command $command): bool => str_starts_with($command::class, 'App\\Commands\\'))
        ->keys()
        ->all());

    expect($visibleCommands)->not->toContain('task:create', 'ai-router:status', 'project:document:list', 'project:document-storage:show', 'vault:status')
        ->and($visibleCommands)->toContain('task:status');
});

it('removes only owned command-surface fixtures and leaves caller configuration intact', function (): void {
    $filesystem = new Filesystem;
    $callerHome = sys_get_temp_dir().'/orbit-cli-command-surface-caller-'.Str::uuid();
    mkdir($callerHome, 0700, true);
    mkdir($this->orbitHome, 0700, true);
    $sentinel = '{"sentinel":"orb-347-caller-config"}'.PHP_EOL;
    file_put_contents($callerHome.'/config.json', $sentinel);
    chmod($callerHome.'/config.json', 0600);
    file_put_contents($this->orbitHome.'/owned.json', '{"owned":true}'.PHP_EOL);

    $filesystem->deleteDirectory($this->orbitHome);

    expect(is_dir($this->orbitHome))->toBeFalse()
        ->and(is_dir($callerHome))->toBeTrue()
        ->and(file_get_contents($callerHome.'/config.json'))->toBe($sentinel);

    $filesystem->deleteDirectory($callerHome);
});

it('registers only the Orbit Schedule adapters', function (): void {
    $commands = app(Kernel::class)->all();

    expect($commands)
        ->toHaveKeys(['schedule:list', 'schedule:run'])
        ->not->toHaveKeys([
            'schedule:finish',
            'schedule:complete',
        ]);
    expect($commands['schedule:list'])->toBeInstanceOf(ListSchedulesCommand::class);
    expect($commands['schedule:run'])->toBeInstanceOf(RunScheduleCommand::class);
});

it('does not expose replaced instance lifecycle names', function (): void {
    expect(app(Kernel::class)->all())->not->toHaveKeys([
        'instance:new',
        'instance:remove',
        'instance:releases',
        'instance:php',
        'instance:deployment-config',
        'instance:prepare-deployment',
    ]);
});

it('does not expose retired Workspace command names', function (): void {
    expect(app(Kernel::class)->all())->not->toHaveKeys([
        'workspace:list',
        'workspace:new',
        'workspace:php',
        'workspace:remove',
        'workspace:show',
    ]);
});

it('rejects retired deployment document and layout commands as unknown', function (string $command): void {
    $output = new BufferedOutput;
    $status = app(Kernel::class)->handle(new StringInput($command), $output);

    expect(collect(app(Kernel::class)->all())->keys()->all())
        ->not->toContain($command)
        ->and($status)
        ->toBe(Command::FAILURE)
        ->and(trim($output->fetch()))
        ->toContain(sprintf('Command "%s" is not defined.', $command));
})->with([
    'instance:deployment-config',
    'instance:prepare-deployment',
]);

it('does not expose replaced definition command names', function (): void {
    expect(app(Kernel::class)->all())->not->toHaveKeys([
        'app:process-definition',
        'app:process-definitions',
        'app:schedule-definition',
        'app:schedule-definitions',
    ]);
});

it('does not expose replaced database connection names', function (): void {
    expect(app(Kernel::class)->all())->not->toHaveKeys([
        'database:add',
        'database:add-user',
        'database:remove',
        'database:attach',
        'database:detach',
    ]);
});

it('offers JSON output for every Orbit product command', function (): void {
    $commands = collect(app(Kernel::class)->all())
        ->reject(static fn (Command $command): bool => $command->isHidden());

    expect($commands->every(
        static fn (Command $command): bool => $command->getDefinition()->hasOption('json'),
    ))->toBeTrue();
});

it('describes the environment lifecycle in command help', function (): void {
    $commands = app(Kernel::class)->all();

    expect($commands['env:import']->getDescription())
        ->toBe('Import the workload environment file into stored Instance configuration.');
    expect($commands['env:import']->getDefinition()->getOption('replace')->getDescription())
        ->toBe('Replace stored-key conflicts while retaining other stored keys');
    expect($commands['env:update']->getDescription())
        ->toBe('Update one stored Instance environment value without changing the workload file.');
    expect($commands['env:update']->getDefinition()->getOption('value')->getDescription())
        ->toContain('quote empty, multiline, or placeholder values for the shell');
    expect($commands['env:sync']->getDescription())
        ->toBe('Synchronize stored Instance configuration to the workload environment file.');
});

it('keeps the exact approved arguments options and defaults', function (): void {
    $expected = [
        'activity:list' => [[], [
            'limit' => '25',
            'request-id' => null,
            'before-id' => null,
            'status' => null,
            'command' => null,
            'caller' => null,
            'target' => null,
            'json' => false,
        ]],
        'activity:show' => [['activity'], ['json' => false]],
        'analytics:credentials' => [[], ['set' => false, 'api-key' => null, 'management-email' => false, 'management-password' => false, 'plugins-domain' => null, 'unset' => false, 'json' => false]],
        'analytics:update' => [['version'], ['json' => false]],
        'project:list' => [[], ['node' => null, 'json' => false]],
        'project:create' => [
            ['slug', 'type', 'repository'],
            ['name' => null, 'node' => null, 'source-access' => null, 'default-branch' => null, 'root' => null, 'task-check' => null, 'task-workspace-routed' => null,
                'json' => false],
        ],
        'project:destroy' => [['project'], ['yes' => false, 'json' => false]],
        'project:dev-deploy-step:create' => [['name'], ['project' => null, 'command' => null, 'timeout' => null, 'required' => null, 'input' => [], 'before' => null, 'after' => null, 'json' => false]],
        'project:dev-deploy-step:destroy' => [['name'], ['project' => null, 'yes' => false, 'json' => false]],
        'project:dev-deploy-step:list' => [[], ['project' => null, 'json' => false]],
        'project:dev-deploy-step:update' => [['name'], ['project' => null, 'command' => null, 'timeout' => null, 'required' => null, 'input' => [], 'clear-inputs' => false, 'before' => null, 'after' => null, 'json' => false]],
        'project:show' => [['project'], ['json' => false]],
        'project:update' => [
            ['project'],
            ['name' => null, 'type' => null, 'slug' => null, 'repository' => null, 'source-access' => null, 'default-branch' => null, 'root' => null, 'task-check' => null, 'clear-task-check' => false, 'task-workspace-routed' => null, 'default-auto-deploy' => null,
                'merge-check' => null, 'clear-merge-check' => false, 'task-implementer-provider' => null, 'task-implementer-model' => null, 'task-implementer-effort' => null,
                'task-reviewer-provider' => null, 'task-reviewer-model' => null, 'task-reviewer-effort' => null, 'clear-task-implementer-agent' => false,
                'clear-task-reviewer-agent' => false, 'task-pr-mode' => null, 'clear-task-pr-mode' => false, 'container-server' => null, 'engine-composed' => null, 'json' => false],
        ],
        'project:maintenance:enable' => [['project'], ['json' => false]],
        'project:maintenance:disable' => [['project'], ['json' => false]],
        'project:maintenance:inspect' => [['project'], ['open' => false, 'idempotency-key' => null, 'json' => false]],
        'project:review-and-merge:enable' => [['project'], ['json' => false]],
        'project:review-and-merge:disable' => [['project'], ['json' => false]],
        'cluster:list' => [[], ['json' => false]],
        'cluster:create' => [['name'], ['tld' => null, 'json' => false]],
        'cluster:node:add' => [['cluster', 'node'], ['json' => false]],
        'cluster:node:remove' => [['cluster', 'node'], ['force' => false, 'json' => false]],
        'cluster:destroy' => [['cluster'], ['force' => false, 'json' => false]],
        'cluster:router:unset' => [['cluster'], ['force' => false, 'idempotency-key' => null, 'json' => false]],
        'cluster:router:set' => [['cluster', 'node'], ['idempotency-key' => null, 'json' => false]],
        'cluster:show' => [['cluster'], ['json' => false]],
        'cluster:update' => [
            ['cluster'],
            ['name' => null, 'tld' => null, 'json' => false],
        ],
        'cluster:activate' => [['cluster'], ['json' => false]],
        'cluster:deactivate' => [['cluster'], ['json' => false]],
        'database:create' => [
            ['slug'],
            [
                'driver' => null,
                'node' => null,
                'host' => null,
                'port' => null,
                'database' => null,
                'path' => null,
                'username' => null,
                'password' => null,
                'server' => null,
                'locale' => null,
                'test-processes' => null,
                'instance' => null,
                'pattern' => [],
                'allow' => [],
                'idempotency-key' => null,
                'json' => false,
            ],
        ],
        'database:describe' => [['slug', 'table'], ['json' => false]],
        'database:destroy' => [['slug'], ['force' => false, 'idempotency-key' => null, 'json' => false]],
        'database:import' => [['slug'], ['file' => null, 'idempotency-key' => null, 'json' => false]],
        'database:list' => [[], ['json' => false]],
        'database:query' => [['slug', 'sql'], ['write' => false, 'idempotency-key' => null, 'json' => false]],
        'database:schema' => [['slug'], ['json' => false]],
        'database:show' => [['slug'], ['json' => false]],
        'database:tables' => [['slug'], ['json' => false]],
        'database:update' => [
            ['slug'],
            [
                'driver' => null,
                'node' => null,
                'host' => null,
                'port' => null,
                'database' => null,
                'path' => null,
                'username' => null,
                'password' => null,
                'idempotency-key' => null,
                'json' => false,
            ],
        ],
        'database:server:update' => [['slug'], ['require-password' => false, 'idempotency-key' => null, 'json' => false]],
        'database:server:create' => [
            ['slug'],
            ['node' => null, 'driver' => null, 'tag' => null, 'port' => null, 'idempotency-key' => null, 'json' => false],
        ],
        'database:server:destroy' => [['slug'], ['force' => false, 'idempotency-key' => null, 'json' => false]],
        'database:server:list' => [[], ['json' => false]],
        'database:server:show' => [['slug'], ['json' => false]],
        'database:user:create' => [
            ['slug'],
            [
                'username' => null,
                'read-only' => false,
                'replication' => false,
                'idempotency-key' => null,
                'json' => false,
            ],
        ],
        'database:user:list' => [['slug'], ['json' => false]],
        'dns:resolve' => [['tld', 'target'], ['reset' => false, 'json' => false]],
        'doctor' => [[], ['node' => null, 'family' => [], 'json' => false]],
        'env:import' => [[], ['instance' => null, 'replace' => false, 'json' => false]],
        'env:sync' => [[], ['instance' => null, 'force' => false, 'json' => false]],
        'env:update' => [[], ['instance' => null, 'key' => null, 'value' => null, 'json' => false]],
        'extension:disable' => [['extension'], ['json' => false]],
        'extension:enable' => [['extension'], ['json' => false]],
        'extension:list' => [[], ['json' => false]],
        'firewall:allow' => [
            ['port'],
            ['node' => null, 'from' => null, 'protocol' => null, 'label' => null, 'idempotency-key' => null, 'json' => false],
        ],
        'firewall:deny' => [
            ['port'],
            ['node' => null, 'from' => null, 'protocol' => null, 'label' => null, 'idempotency-key' => null, 'json' => false],
        ],
        'firewall:list' => [[], ['node' => null, 'managed' => false, 'live' => false, 'json' => false]],
        'firewall:remove' => [['port'], ['node' => null, 'from' => null, 'protocol' => null, 'yes' => false, 'idempotency-key' => null, 'json' => false]],
        'gateway:add' => [['gateway'], ['name' => 'default', 'ca' => null, 'accept-ca-change' => false, 'use' => false, 'json' => false]],
        'gateway:auto-release:disable' => [[], ['json' => false]],
        'gateway:auto-release:enable' => [[], ['json' => false]],
        'gateway:auto-release:resume' => [[], ['json' => false]],
        'gateway:auto-release:status' => [[], ['json' => false]],
        'gateway:release:deploy' => [['commit'], ['reconcile' => false, 'json' => false]],
        'gateway:release:list' => [[], ['json' => false]],
        'gateway:release:rollback' => [['release'], ['yes' => false, 'json' => false]],
        'gateway:release:show' => [['release'], ['json' => false]],
        'gateway:remove' => [['name'], ['force' => false, 'yes' => false, 'json' => false]],
        'gateway:status' => [[], ['json' => false]],
        'gateway:trust' => [[], ['accept-ca-change' => false, 'json' => false]],
        'gateway:use' => [['name'], ['json' => false]],
        'github:app:destroy' => [[], ['yes' => false, 'json' => false]],
        'github:app:install' => [[], ['name' => null, 'owner' => null, 'json' => false]],
        'github:app:show' => [[], ['json' => false]],
        'github:app:sync' => [[], ['json' => false]],
        'instance:analytics:disable' => [['instance'], ['yes' => false, 'json' => false]],
        'instance:analytics:enable' => [['instance'], ['host' => [], 'json' => false]],
        'instance:analytics:show' => [['instance'], ['json' => false]],
        'instance:clone' => [
            ['candidate', 'node', 'name'],
            ['preview-name' => null, 'branch' => null, 'sqlite-source-path' => null, 'idempotency-key' => null, 'json' => false],
        ],
        'instance:create' => [
            ['project', 'node', 'name'],
            [
                'root' => null,
                'domain' => null,
                'branch' => null,
                'database-server' => null,
                'idempotency-key' => null,
                'wait-active' => false,
                'json' => false,
            ],
        ],
        'instance:database:add' => [
            ['slug'],
            ['instance' => null, 'prefix' => null, 'replace' => false, 'network' => null, 'shared' => false, 'no-shared' => false, 'json' => false],
        ],
        'instance:database:remove' => [
            ['slug'],
            ['instance' => null, 'prefix' => null, 'force' => false, 'json' => false],
        ],
        'instance:deploy:automatic:resolve' => [['instance', 'request_key', 'commit'], ['caller-node' => null, 'json' => false]],
        'instance:deploy' => [['instance'], ['commit' => null, 'idempotency-key' => null, 'json' => false]],
        'instance:deploy-step:create' => [
            ['instance', 'name'],
            [
                'command' => null,
                'phase' => 'before_activation',
                'required' => null,
                'timeout' => null,
                'before' => null,
                'after' => null,
                'json' => false,
            ],
        ],
        'instance:deploy-step:destroy' => [['instance', 'name'], ['yes' => false, 'json' => false]],
        'instance:deploy-step:list' => [['instance'], ['json' => false]],
        'instance:deploy-step:update' => [
            ['instance', 'name'],
            [
                'command' => null,
                'phase' => null,
                'required' => null,
                'timeout' => null,
                'before' => null,
                'after' => null,
                'json' => false,
            ],
        ],
        'instance:deployment:list' => [['instance'], ['json' => false]],
        'instance:deployment:show' => [['deployment'], ['json' => false]],
        'instance:destroy' => [['instance'], ['yes' => false, 'force' => false, 'idempotency-key' => null, 'json' => false]],
        'instance:list' => [[], ['json' => false]],
        'instance:mail:update' => [['instance'], ['json' => false]],
        'instance:sleep' => [['instance'], ['idempotency-key' => null, 'json' => false]],
        'instance:unregister' => [['instance'], ['yes' => false, 'idempotency-key' => null, 'json' => false]],
        'instance:wake' => [['instance'], ['idempotency-key' => null, 'json' => false]],
        'instance:server:switch' => [['instance'], ['idempotency-key' => null, 'json' => false]],
        'instance:logs' => [['instance'], ['lines' => '100', 'follow' => false, 'json' => false]],
        'instance:migrate' => [['instance'], ['force' => false, 'idempotency-key' => null, 'json' => false]],
        'instance:node-service:attach' => [['instance'], ['process' => null, 'protocol' => 'tcp', 'port' => null, 'host-env-key' => null, 'port-env-key' => null, 'json' => false]],
        'instance:node-service:detach' => [['instance', 'target'], ['yes' => false, 'json' => false]],
        'instance:node-service:list' => [['instance'], ['json' => false]],
        'instance:register' => [
            [],
            [
                'path' => null,
                'project' => null,
                'name' => null,
                'root' => null,
                'domain' => null,
                'yes' => false,
                'setup' => false,
                'idempotency-key' => null,
                'json' => false,
            ],
        ],
        'instance:rename' => [['instance'], ['branch' => null, 'domain' => null, 'json' => false]],
        'instance:setup' => [['instance'], ['idempotency-key' => null, 'json' => false]],
        'instance:setup-step:create' => [
            ['name'],
            [
                'project' => null,
                'command' => null,
                'timeout' => null,
                'before' => null,
                'after' => null,
                'rebalance' => [],
                'json' => false,
            ],
        ],
        'instance:setup-step:destroy' => [['name'], ['project' => null, 'yes' => false, 'json' => false]],
        'instance:setup-step:list' => [[], ['project' => null, 'json' => false]],
        'instance:setup-step:update' => [
            ['name'],
            [
                'project' => null,
                'command' => null,
                'timeout' => null,
                'before' => null,
                'after' => null,
                'rebalance' => [],
                'json' => false,
            ],
        ],
        'instance:teardown-step:create' => [
            ['name'],
            [
                'project' => null,
                'command' => null,
                'timeout' => null,
                'before' => null,
                'after' => null,
                'rebalance' => [],
                'json' => false,
            ],
        ],
        'instance:teardown-step:destroy' => [['name'], ['project' => null, 'yes' => false, 'json' => false]],
        'instance:teardown-step:list' => [[], ['project' => null, 'json' => false]],
        'instance:teardown-step:update' => [
            ['name'],
            [
                'project' => null,
                'command' => null,
                'timeout' => null,
                'before' => null,
                'after' => null,
                'rebalance' => [],
                'json' => false,
            ],
        ],
        'instance:release:list' => [['instance'], ['json' => false]],
        'instance:rollback' => [['instance'], ['release' => null, 'idempotency-key' => null, 'json' => false]],
        'instance:show' => [['instance'], ['json' => false]],
        'instance:transfer' => [
            ['instance', 'node'],
            ['name' => null, 'sqlite-source-path' => null, 'force' => false, 'idempotency-key' => null, 'json' => false],
        ],
        'instance:update' => [['instance'], ['branch' => null, 'shared-paths' => null, 'json' => false]],
        'instance:auto-deploy:enable' => [['instance'], ['json' => false]],
        'instance:auto-deploy:disable' => [['instance'], ['json' => false]],
        'instance:websocket:add' => [['app'], ['instance' => null, 'public' => false, 'json' => false]],
        'instance:websocket:remove' => [['app'], ['instance' => null, 'force' => false, 'json' => false]],
        'metrics:credentials' => [[], ['reset' => false, 'json' => false]],
        'metrics:disable' => [[], ['force' => false, 'purge-data' => false, 'json' => false]],
        'metrics:enable' => [['node'], ['json' => false]],
        'metrics:exporter:disable' => [['node'], ['json' => false]],
        'metrics:exporter:enable' => [['node'], ['json' => false]],
        'metrics:status' => [[], ['json' => false]],
        'node:access:add' => [['consumer', 'serving'], ['json' => false]],
        'node:access:remove' => [['consumer', 'serving'], ['force' => false, 'json' => false]],
        'node:add' => [
            ['name', 'host'],
            [
                'ssh-port' => '22',
                'user' => null,
                'orbit-user' => null,
                'platform' => 'linux',
                'architecture' => null,
                'tld' => null,
                'role' => [],
                'host-key-fingerprint' => null,
                'cluster' => null,
                'wireguard-ip' => null,
                'lan-ip' => null,
                'dns-server' => null,
                'setting' => [],
                'json' => false,
            ],
        ],
        'node:converge' => [['node'], ['base' => false, 'roles' => null, 'full' => false, 'idempotency-key' => null, 'json' => false]],
        'node:list' => [[], ['json' => false]],
        'node:metrics' => [['node'], ['json' => false]],
        'node:remove' => [['node'], ['force' => false, 'offline' => false, 'idempotency-key' => null, 'json' => false]],
        'node:update' => [['node'], ['name' => null, 'platform' => null, 'reboot-hold' => null, 'primary-agent' => null, 'lan-ip' => null, 'apps-path' => null, 'ci-places' => null, 'ci-proof-only' => false, 'no-ci-proof-only' => false, 'no-ci' => false, 'idempotency-key' => null, 'json' => false]],
        'node:wireguard-key' => [['node', 'public-key'], ['json' => false]],
        'operation:cancel' => [['operation'], ['json' => false]],
        'operation:list' => [[], ['status' => null, 'kind' => null, 'instance' => null, 'limit' => null, 'cursor' => null, 'json' => false]],
        'operation:show' => [['operation'], ['json' => false]],
        'node:role:add' => [['node', 'role'], ['converge' => false, 'full' => false, 'idempotency-key' => null, 'postgres-process' => null, 'clickhouse-process' => null, 'json' => false]],
        'node:role:list' => [['node'], ['json' => false]],
        'node:role:relocate' => [['node', 'role'], ['force' => false, 'from' => null, 'idempotency-key' => null, 'json' => false]],
        'node:role:remove' => [
            ['node', 'role'],
            ['force' => false, 'purge-data' => false, 'offline' => false, 'idempotency-key' => null, 'json' => false],
        ],
        'node:show' => [['node'], ['json' => false]],
        'process:create' => [
            ['name'],
            [
                'instance' => null,
                'preset' => null,
                'node' => null,
                'project' => null,
                'for' => null,
                'runtime' => 'systemd',
                'command' => [],
                'image' => null,
                'working-directory' => null,
                'user' => null,
                'environment' => [],
                'port' => [],
                'volume' => [],
                'restart' => 'never',
                'keep-alive' => false,
                'no-restart-on-deploy' => false,
                'start' => false,
                'idempotency-key' => null,
                'json' => false,
            ],
        ],
        'process:list' => [[], ['instance' => null, 'node' => null, 'project' => null, 'json' => false]],
        'process:logs' => [['process'], ['lines' => '100', 'follow' => false, 'json' => false]],
        'process:destroy' => [['process'], ['project' => null, 'instance' => null, 'yes' => false, 'idempotency-key' => null, 'json' => false]],
        'process:restart' => [['process'], ['idempotency-key' => null, 'json' => false]],
        'process:show' => [['name'], ['project' => null, 'json' => false]],
        'process:start' => [['process'], ['idempotency-key' => null, 'json' => false]],
        'process:stop' => [['process'], ['idempotency-key' => null, 'json' => false]],
        'process:upgrade' => [['process', 'version'], ['idempotency-key' => null, 'json' => false]],
        'process:artifact:set' => [['process'], ['preset' => null, 'repository' => null, 'asset' => null, 'binary' => null, 'checksums' => null, 'version-args' => [], 'json' => false]],
        'process:artifact:unset' => [['process'], ['json' => false]],
        'process:update' => [
            ['name'],
            [
                'project' => null,
                'for' => null,
                'runtime' => null,
                'command' => [],
                'image' => null,
                'working-directory' => null,
                'environment' => [],
                'port' => [],
                'volume' => [],
                'restart' => null,
                'keep-alive' => false,
                'no-restart-on-deploy' => false,
                'clear-working-directory' => false,
                'clear-restart' => false,
                'clear-keep-alive' => false,
                'clear-restart-on-deploy' => false,
                'clear-environment-file' => false,
                'clear-environment' => false,
                'clear-ports' => false,
                'clear-volumes' => false,
                'clear-required-mount-paths' => false,
                'user' => null,
                'idempotency-key' => null,
                'json' => false,
            ],
        ],
        'profile' => [['url'], ['instance' => null, 'path' => null, 'as-first-user' => false, 'user' => null, 'json' => false]],
        'realtime:show' => [[], ['json' => false]],
        'realtime:logs' => [[], ['follow' => false, 'types' => null, 'json' => false]],
        'route:list' => [[], ['json' => false]],
        'route:create' => [
            ['instance', 'domain'],
            [
                'publication' => 'private',
                'node' => null,
                'ingress' => null,
                'upstream' => null,
                'process' => null,
                'web-root' => null,
                'idempotency-key' => null,
                'json' => false,
            ],
        ],
        'route:destroy' => [['route'], ['yes' => false, 'offline' => false, 'idempotency-key' => null, 'json' => false]],
        'route:show' => [['route'], ['json' => false]],
        'route:target:unset' => [['route'], ['yes' => false, 'json' => false]],
        'route:target:set' => [['route', 'target'], ['targets' => [], 'reassign' => [], 'remove' => [], 'idempotency-key' => null, 'json' => false]],
        'route:update' => [['route'], ['domain' => null, 'publication' => null, 'web-root' => null, 'idempotency-key' => null, 'json' => false]],
        'schedule:disable' => [['schedule'], ['idempotency-key' => null, 'json' => false]],
        'schedule:enable' => [['schedule'], ['idempotency-key' => null, 'json' => false]],
        'schedule:create' => [[
            'name',
        ], [
            'node' => null,
            'instance' => null,
            'project' => null,
            'for' => null,
            'calendar' => null,
            'command' => null,
            'timeout' => '3600',
            'no-start' => false,
            'idempotency-key' => null,
            'json' => false,
        ]],
        'schedule:list' => [[], ['project' => null, 'json' => false]],
        'schedule:logs' => [['schedule'], ['lines' => '100', 'follow' => false, 'json' => false]],
        'schedule:destroy' => [['schedule'], ['project' => null, 'yes' => false, 'idempotency-key' => null, 'json' => false]],
        'schedule:run' => [['schedule'], ['idempotency-key' => null, 'json' => false]],
        'schedule:show' => [['schedule'], ['project' => null, 'json' => false]],
        'schedule:update' => [[
            'name',
        ], [
            'project' => null,
            'for' => null,
            'calendar' => null,
            'command' => null,
            'timeout' => '3600',
            'json' => false,
        ]],
        'self-update' => [[], ['allow-downgrade' => false, 'allow-downgrade-to' => null, 'json' => false]],
        'tool:adopt' => [
            ['package'],
            ['node' => null, 'manager' => null, 'constraint' => null, 'repository' => null, 'yes' => false, 'json' => false],
        ],
        'tool:apt-repository-add' => [[], ['node' => null, 'name' => null, 'definition' => null, 'idempotency-key' => null, 'json' => false]],
        'tool:apt-repository-list' => [[], ['node' => null, 'json' => false]],
        'tool:apt-repository-remove' => [['repository'], ['yes' => false, 'idempotency-key' => null, 'json' => false]],
        'tool:apt-repository-show' => [['repository'], ['json' => false]],
        'tool:converge' => [[], ['node' => null, 'tool-id' => [], 'idempotency-key' => null, 'json' => false]],
        'tool:install' => [
            ['package'],
            ['node' => null, 'manager' => null, 'constraint' => null, 'tool-version' => null, 'repository' => null, 'idempotency-key' => null, 'json' => false],
        ],
        'tool:list' => [[], ['node' => null, 'json' => false]],
        'tool:manager:list' => [[], ['node' => null, 'json' => false]],
        'tool:mode' => [[], ['export' => null, 'json' => false]],
        'tool:mode:set' => [['mode'], ['catalog' => null, 'json' => false]],
        'task:question:close' => [['question'], [
            'status' => null,
            'reason' => null,
            'json' => false,
        ]],
        'task:question:list' => [[], [
            'project' => null,
            'cause' => null,
            'status' => null,
            'since' => null,
            'json' => false,
        ]],
        'task:comment:create' => [['task'], ['type' => null, 'body' => null, 'author' => null, 'agent-thread' => null, 'json' => false]],
        'task:comment:list' => [['task'], ['json' => false]],
        'task:status' => [[], ['json' => false]],
        'tool:remove' => [['tool'], ['yes' => false, 'idempotency-key' => null, 'json' => false]],
        'tool:scan' => [[], ['node' => null, 'json' => false]],
        'tool:show' => [['tool'], ['json' => false]],
        'tool:update' => [['tool'], ['tool-version' => null, 'repository' => null, 'idempotency-key' => null, 'json' => false]],
        'websocket:app:create' => [['name'], ['operation-key' => null, 'json' => false]],
        'websocket:app:destroy' => [['name'], ['force' => false, 'operation-key' => null, 'json' => false]],
        'websocket:app:list' => [[], ['json' => false]],
        'websocket:app:rotate' => [['name'], ['force' => false, 'operation-key' => null, 'json' => false]],
        'websocket:app:show' => [['name'], ['json' => false]],
        'websocket:operation:show' => [['id'], ['json' => false]],
        'websocket:sync' => [[], ['wait' => '60', 'operation-key' => null, 'json' => false]],
        'vault:setup' => [[], [
            'url' => null,
            'client-id' => null,
            'client-secret-file' => null,
            'master-password-file' => null,
            'organization' => null,
            'collection' => null,
            'idempotency-key' => null,
            'json' => false,
        ]],
        'vault:status' => [[], ['json' => false]],
        'vault:sync' => [[], ['confirm-deletes' => false, 'idempotency-key' => null, 'json' => false]],
        'vault:destroy' => [[], ['keep-items' => false, 'yes' => false, 'idempotency-key' => null, 'json' => false]],
    ];
    $globalOptions = [
        'help',
        'silent',
        'quiet',
        'verbose',
        'version',
        'ansi',
        'no-ansi',
        'no-interaction',
        'env',
    ];
    $commands = app(Kernel::class)->all();

    foreach ($expected as $name => [$arguments, $options]) {
        $definition = $commands[$name]->getDefinition();
        $actualOptions = collect($definition->getOptions())
            ->except($globalOptions)
            ->map(static fn ($option): mixed => $option->getDefault())
            ->all();

        expect(array_keys($definition->getArguments()))->toBe($arguments);
        $optionalArguments = match ($name) {
            'dns:resolve' => ['target'],
            'node:add' => ['host'],
            'node:wireguard-key' => ['node', 'public-key'],
            'node:update', 'node:converge', 'node:metrics', 'node:show', 'node:role:list' => ['node'],
            'node:role:add' => ['node', 'role'],
            'instance:node-service:attach', 'instance:node-service:list', 'instance:unregister' => ['instance'],
            'instance:node-service:detach' => ['instance', 'target'],
            'firewall:allow' => ['port'],
            'project:document:list' => ['project'],
            'project:document:search' => ['project', 'query'],
            'project:document:create' => ['project', 'name'],
            'project:document:versions', 'project:document:upload', 'project:document:archive',
            'project:document:update', 'project:document:read', 'project:document:restore-version',
            'project:document:remove', 'project:document:write', 'project:document:show',
            'project:document:restore', 'project:document:download' => ['project', 'entry'],
            'task:agent:show' => ['task', 'session'],
            'task:start', 'task:check', 'task:publish', 'task:sync', 'task:turn' => ['task'],
            'profile' => ['url'],
            'tool:install' => ['package'],
            'metrics:enable' => ['node'],
            'analytics:update' => ['version'],
            'process:update' => ['name'],
            'gateway:release:deploy' => ['commit'],
            'gateway:release:rollback', 'gateway:release:show' => ['release'],
            'route:create' => ['instance', 'domain'],
            'task:agent:list', 'task:egress', 'task:cancel', 'task:complete', 'task:show', 'task:update', 'task:comment:create', 'task:comment:list', 'task:destroy' => ['task'],
            'task:create' => ['title'],
            'project:create' => ['repository'],
            'task:question:close' => ['question'],
            default => [],
        };
        expect(collect($definition->getArguments())
            ->reject(static fn ($argument, string $argumentName): bool => in_array(
                $argumentName,
                $optionalArguments,
                strict: true,
            ))
            ->every(static fn ($argument): bool => $argument->isRequired()))
            ->toBeTrue($name);
        expect(
            collect($definition->getArguments())
                ->only($optionalArguments)
                ->every(static fn ($argument): bool => ! $argument->isRequired()),
        )
            ->toBeTrue($name);
        expect($actualOptions)->toBe($options);
    }
});

it('routes every Orbit product command through the shared output boundary', function (): void {
    $commands = collect(app(Kernel::class)->all())
        ->reject(static fn (Command $command): bool => $command->isHidden());

    expect($commands->every(
        static fn (Command $command): bool => $command instanceof GatewayCommand,
    ))->toBeTrue();
});

it('does not let command classes bypass the shared failure renderer', function (): void {
    $commandFiles = app(Filesystem::class)->allFiles(app_path('Commands'));

    foreach ($commandFiles as $commandFile) {
        $contents = file_get_contents($commandFile->getPathname());

        expect($contents)
            ->toBeString()
            ->not->toMatch('/->\s*error\s*\(/');
    }
});

it('does not execute local or remote shell processes from command classes', function (): void {
    $commandFiles = app(Filesystem::class)->allFiles(app_path('Commands'));

    foreach ($commandFiles as $commandFile) {
        $contents = file_get_contents($commandFile->getPathname());

        expect($contents)
            ->toBeString()
            ->not->toMatch(
                '/Symfony\\\\Component\\\\Process|Facades\\\\Process|shell_exec|proc_open|passthru|\\bsystem\s*\(/',
            );
    }
});

it('renders one exact json failure envelope for every Orbit product command', function (): void {
    $mock = MockClient::global();
    $profileMissing = [
        'code' => 'gateway.profile_missing',
        'message' => 'No active gateway profile.',
    ];
    $cases = [
        'activity:list' => [[], ...$profileMissing],
        'activity:show' => [['activity' => '1'], ...$profileMissing],
        'analytics:credentials' => [[], ...$profileMissing],
        'analytics:update' => [['version' => '3.2.1'], ...$profileMissing],
        'project:list' => [[], ...$profileMissing],
        'project:create' => [['slug' => 'app', 'type' => 'laravel-app', 'repository' => 'https://example.test/app.git'], ...$profileMissing],
        'project:destroy' => [['project' => '1'], ...$profileMissing],
        'project:dev-deploy-step:create' => [['name' => 'install', '--project' => '1', '--command' => 'true'], ...$profileMissing],
        'project:dev-deploy-step:destroy' => [['name' => 'install', '--project' => '1', '--yes' => true], ...$profileMissing],
        'project:dev-deploy-step:list' => [['--project' => '1'], ...$profileMissing],
        'project:dev-deploy-step:update' => [['name' => 'install', '--project' => '1', '--required' => 'false'], ...$profileMissing],
        'project:show' => [['project' => '1'], ...$profileMissing],
        'project:update' => [['project' => '1', '--slug' => 'shop'], ...$profileMissing],
        'project:maintenance:enable' => [['project' => '1'], ...$profileMissing],
        'project:maintenance:disable' => [['project' => '1'], ...$profileMissing],
        'project:maintenance:inspect' => [['project' => '1'], ...$profileMissing],
        'project:review-and-merge:enable' => [['project' => '1'], ...$profileMissing],
        'project:review-and-merge:disable' => [['project' => '1'], ...$profileMissing],
        'cluster:list' => [[], ...$profileMissing],
        'cluster:create' => [['name' => 'development'], ...$profileMissing],
        'cluster:node:add' => [['cluster' => '1', 'node' => '2'], ...$profileMissing],
        'cluster:node:remove' => [
            ['cluster' => '1', 'node' => '2', '--force' => true],
            ...$profileMissing,
        ],
        'cluster:destroy' => [['cluster' => '1', '--force' => true], ...$profileMissing],
        'cluster:router:unset' => [['cluster' => '1', '--force' => true], ...$profileMissing],
        'cluster:router:set' => [['cluster' => '1', 'node' => '2'], ...$profileMissing],
        'cluster:show' => [['cluster' => '1'], ...$profileMissing],
        'cluster:update' => [['cluster' => '1', '--name' => 'renamed'], ...$profileMissing],
        'cluster:activate' => [['cluster' => '1'], ...$profileMissing],
        'cluster:deactivate' => [['cluster' => '1'], ...$profileMissing],
        'database:create' => [[
            'slug' => 'app',
            '--driver' => 'mysql',
            '--host' => 'db.example.test',
            '--database' => 'app',
            '--username' => 'app',
            '--password' => 'secret',
        ], ...$profileMissing],
        'database:describe' => [['slug' => 'app', 'table' => 'users'], ...$profileMissing],
        'database:destroy' => [['slug' => 'app', '--force' => true], ...$profileMissing],
        'database:import' => [['slug' => 'app', '--file' => '/home/orbit/app.sql'], ...$profileMissing],
        'database:list' => [[], ...$profileMissing],
        'database:query' => [['slug' => 'app', 'sql' => 'SELECT 1'], ...$profileMissing],
        'database:schema' => [['slug' => 'app'], ...$profileMissing],
        'database:show' => [['slug' => 'app'], ...$profileMissing],
        'database:tables' => [['slug' => 'app'], ...$profileMissing],
        'database:update' => [['slug' => 'app', '--host' => 'db.example.test'], ...$profileMissing],
        'database:server:update' => [['slug' => 'beast-valkey', '--require-password' => true], ...$profileMissing],
        'database:server:create' => [['slug' => 'beast-mysql', '--node' => '7'], ...$profileMissing],
        'database:server:destroy' => [['slug' => 'beast-mysql', '--force' => true], ...$profileMissing],
        'database:server:list' => [[], ...$profileMissing],
        'database:server:show' => [['slug' => 'beast-mysql'], ...$profileMissing],
        'database:user:create' => [[
            'slug' => 'app',
            '--username' => 'app',
        ], ...$profileMissing],
        'database:user:list' => [['slug' => 'app'], ...$profileMissing],
        'dns:resolve' => [
            ['tld' => '.validation-secret', 'target' => '127.0.0.1'],
            'code' => 'dns.tld_invalid',
            'message' => 'Development TLD must be one lowercase DNS label without a leading dot.',
        ],
        'doctor' => [[], ...$profileMissing],
        'env:import' => [['--instance' => 'app.com'], ...$profileMissing],
        'env:sync' => [['--instance' => 'app.com'], ...$profileMissing],
        'env:update' => [
            ['--instance' => 'app.com', '--key' => 'PRIVATE_VALUE', '--value' => 'validation-secret'],
            ...$profileMissing,
        ],
        'extension:disable' => [['extension' => 'validation-secret'], ...$profileMissing],
        'extension:enable' => [['extension' => 'validation-secret'], ...$profileMissing],
        'firewall:allow' => [['port' => '443', '--node' => '1'], ...$profileMissing],
        'firewall:deny' => [['port' => '443', '--node' => '1'], ...$profileMissing],
        'firewall:list' => [['--node' => '1'], ...$profileMissing],
        'firewall:remove' => [['port' => '443', '--node' => '1', '--yes' => true], ...$profileMissing],
        'gateway:add' => [
            ['gateway' => 'http://validation-secret'],
            'code' => 'gateway.profile_invalid',
            'message' => 'Gateway URL must use HTTPS.',
        ],
        'gateway:auto-release:disable' => [[], ...$profileMissing],
        'gateway:auto-release:enable' => [[], ...$profileMissing],
        'gateway:auto-release:resume' => [[], ...$profileMissing],
        'gateway:auto-release:status' => [[], ...$profileMissing],
        'gateway:release:deploy' => [['commit' => 'abcdef1234567890abcdef1234567890abcdef12'], ...$profileMissing],
        'gateway:release:list' => [[], ...$profileMissing],
        'gateway:release:rollback' => [['release' => 'abcdef123456', '--yes' => true], ...$profileMissing],
        'gateway:release:show' => [['release' => '1'], ...$profileMissing],
        'gateway:remove' => [
            ['name' => 'validation-secret'],
            'code' => 'gateway.profile_not_found',
            'message' => 'Gateway profile does not exist.',
        ],
        'gateway:status' => [[], ...$profileMissing],
        'gateway:trust' => [[], ...$profileMissing],
        'gateway:use' => [
            ['name' => 'validation-secret'],
            'code' => 'gateway.profile_not_found',
            'message' => 'Gateway profile does not exist.',
        ],
        'github:app:destroy' => [['--yes' => true], ...$profileMissing],
        'github:app:install' => [[], ...$profileMissing],
        'github:app:show' => [[], ...$profileMissing],
        'github:app:sync' => [[], ...$profileMissing],
        'instance:analytics:disable' => [['instance' => '1', '--yes' => true], ...$profileMissing],
        'instance:analytics:enable' => [['instance' => '1'], ...$profileMissing],
        'instance:analytics:show' => [['instance' => '1'], ...$profileMissing],
        'instance:clone' => [
            ['candidate' => '1', 'node' => '2', 'name' => 'web', '--preview-name' => 'web'],
            ...$profileMissing,
        ],
        'instance:create' => [['project' => '1', 'node' => '1', 'name' => 'web'], ...$profileMissing],
        'instance:database:add' => [[
            'slug' => 'app',
            '--instance' => '12',
        ], ...$profileMissing],
        'instance:database:remove' => [[
            'slug' => 'app',
            '--instance' => '12',
            '--force' => true,
        ], ...$profileMissing],
        'instance:deploy:automatic:resolve' => [['instance' => '1', 'request_key' => 'lost', 'commit' => str_repeat('a', 40)], ...$profileMissing],
        'instance:deploy' => [['instance' => '1'], ...$profileMissing],
        'instance:deploy-step:create' => [['instance' => '1', 'name' => 'migrate', '--command' => 'true'], ...$profileMissing],
        'instance:deploy-step:destroy' => [['instance' => '1', 'name' => 'migrate'], ...$profileMissing],
        'instance:deploy-step:list' => [['instance' => '1'], ...$profileMissing],
        'instance:deploy-step:update' => [['instance' => '1', 'name' => 'migrate', '--command' => 'true'], ...$profileMissing],
        'instance:deployment:list' => [['instance' => '1'], ...$profileMissing],
        'instance:deployment:show' => [['deployment' => '1'], ...$profileMissing],
        'instance:destroy' => [['instance' => '1'], ...$profileMissing],
        'instance:list' => [[], ...$profileMissing],
        'instance:mail:update' => [['instance' => '1'], ...$profileMissing],
        'instance:sleep' => [['instance' => '1'], ...$profileMissing],
        'instance:wake' => [['instance' => '1'], ...$profileMissing],
        'instance:server:switch' => [['instance' => '1'], ...$profileMissing],
        'instance:logs' => [['instance' => '1'], ...$profileMissing],
        'instance:migrate' => [['instance' => '1', '--force' => true], ...$profileMissing],
        'instance:node-service:attach' => [['instance' => '1', '--process' => '1', '--port' => '1025', '--host-env-key' => 'MAIL_HOST', '--port-env-key' => 'MAIL_PORT'], ...$profileMissing],
        'instance:node-service:detach' => [['instance' => '1', 'target' => '1', '--yes' => true], ...$profileMissing],
        'instance:node-service:list' => [['instance' => '1'], ...$profileMissing],
        'instance:register' => [
            ['--project' => '1', '--no-interaction' => true, '--path' => '/tmp/orbit-command-surface-not-git'],
            'code' => 'instance.source_invalid',
            'message' => 'The current path is not a supported Git checkout or worktree.',
        ],
        'instance:rename' => [['instance' => '1', '--branch' => 't3code/login'], ...$profileMissing],
        'instance:restore' => [['instance' => '1'], ...$profileMissing],
        'instance:unregister' => [['instance' => '1'], ...$profileMissing],
        'instance:complete' => [['instance' => '1'], ...$profileMissing],
        'instance:setup' => [['instance' => '1'], ...$profileMissing],
        'instance:setup-step:create' => [['name' => 'install-php', '--project' => '1', '--command' => 'true'], ...$profileMissing],
        'instance:setup-step:destroy' => [['name' => 'install-php', '--project' => '1', '--yes' => true], ...$profileMissing],
        'instance:setup-step:list' => [['--project' => '1'], ...$profileMissing],
        'instance:setup-step:update' => [['name' => 'install-php', '--project' => '1', '--command' => 'true'], ...$profileMissing],
        'instance:teardown-step:create' => [['name' => 'drop-sqlite', '--project' => '1', '--command' => 'true'], ...$profileMissing],
        'instance:teardown-step:destroy' => [['name' => 'drop-sqlite', '--project' => '1', '--yes' => true], ...$profileMissing],
        'instance:teardown-step:list' => [['--project' => '1'], ...$profileMissing],
        'instance:teardown-step:update' => [['name' => 'drop-sqlite', '--project' => '1', '--command' => 'true'], ...$profileMissing],
        'instance:release:list' => [['instance' => '1'], ...$profileMissing],
        'instance:rollback' => [['instance' => '1', '--release' => 'release-a'], ...$profileMissing],
        'instance:show' => [['instance' => '1'], ...$profileMissing],
        'instance:transfer' => [
            ['instance' => '1', 'node' => '2', '--force' => true],
            ...$profileMissing,
        ],
        'instance:update' => [['instance' => '1', '--branch' => 'main'], ...$profileMissing],
        'instance:auto-deploy:enable' => [['instance' => '1'], ...$profileMissing],
        'instance:auto-deploy:disable' => [['instance' => '1'], ...$profileMissing],
        'instance:websocket:add' => [['--instance' => '12', 'app' => 'hauzer'], ...$profileMissing],
        'instance:websocket:remove' => [['--instance' => '12', 'app' => 'hauzer', '--force' => true], ...$profileMissing],
        'metrics:credentials' => [[], ...$profileMissing],
        'metrics:disable' => [['--force' => true], ...$profileMissing],
        'metrics:enable' => [['node' => '1'], ...$profileMissing],
        'metrics:exporter:disable' => [['node' => '1'], ...$profileMissing],
        'metrics:exporter:enable' => [['node' => '1'], ...$profileMissing],
        'metrics:status' => [[], ...$profileMissing],
        'node:access:add' => [['consumer' => '2', 'serving' => '3'], ...$profileMissing],
        'node:access:remove' => [['consumer' => '2', 'serving' => '3', '--force' => true], ...$profileMissing],
        'node:add' => [['name' => 'node', 'host' => 'node.test'], ...$profileMissing],
        'node:converge' => [['node' => '1'], ...$profileMissing],
        'node:list' => [[], ...$profileMissing],
        'node:metrics' => [['node' => '1'], ...$profileMissing],
        'node:remove' => [['node' => '1', '--force' => true], ...$profileMissing],
        'node:role:add' => [['node' => '7', 'role' => 'app-dev'], ...$profileMissing],
        'node:role:list' => [['node' => '7'], ...$profileMissing],
        'node:role:relocate' => [['node' => '7', 'role' => 'gateway', '--force' => true], ...$profileMissing],
        'node:role:remove' => [['node' => '7', 'role' => 'app-dev', '--force' => true], ...$profileMissing],
        'node:update' => [['node' => '1', '--apps-path' => '/srv/orbit/apps'], ...$profileMissing],
        'node:wireguard-key' => [['node' => '1', 'public-key' => base64_encode(str_repeat('n', 32))], ...$profileMissing],
        'node:show' => [['node' => '1'], ...$profileMissing],
        'operation:cancel' => [['operation' => '1'], ...$profileMissing],
        'operation:list' => [[], ...$profileMissing],
        'operation:show' => [['operation' => '1'], ...$profileMissing],
        'process:create' => [
            ['name' => 'worker', '--instance' => '1', '--command' => ['/usr/bin/php']],
            ...$profileMissing,
        ],
        'process:list' => [['--instance' => '1'], ...$profileMissing],
        'process:logs' => [['process' => '1'], ...$profileMissing],
        'process:destroy' => [['process' => '1'], ...$profileMissing],
        'process:restart' => [['process' => '1'], ...$profileMissing],
        'process:show' => [['name' => 'worker', '--project' => '1'], ...$profileMissing],
        'process:start' => [['process' => '1'], ...$profileMissing],
        'process:stop' => [['process' => '1'], ...$profileMissing],
        'process:upgrade' => [['process' => '1', 'version' => '8.0.80'], ...$profileMissing],
        'process:artifact:set' => [['process' => '1', '--preset' => 'cliproxyapi'], ...$profileMissing],
        'process:artifact:unset' => [['process' => '1'], ...$profileMissing],
        'process:update' => [[
            'name' => 'worker',
            '--project' => '1',
            '--for' => 'development',
            '--command' => ['/usr/bin/php'],
        ], ...$profileMissing],
        'profile' => [
            ['url' => 'ftp://docs.test/archive'],
            'code' => 'profile.validation_failed',
            'message' => 'URL to profile must be an absolute HTTP or HTTPS URL.',
        ],
        'realtime:show' => [[], ...$profileMissing],
        'realtime:logs' => [['--follow' => true], ...$profileMissing],
        'route:list' => [[], ...$profileMissing],
        'route:create' => [['instance' => '1', 'domain' => 'app.test'], ...$profileMissing],
        'route:destroy' => [['route' => '1'], ...$profileMissing],
        'route:show' => [['route' => '1'], ...$profileMissing],
        'route:target:unset' => [['route' => '1'], ...$profileMissing],
        'route:target:set' => [['route' => '1', 'target' => '2'], ...$profileMissing],
        'route:update' => [['route' => '1', '--publication' => 'private'], ...$profileMissing],
        'schedule:disable' => [[
            'schedule' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], ...$profileMissing],
        'schedule:enable' => [[
            'schedule' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], ...$profileMissing],
        'schedule:create' => [[
            'name' => 'daily-report',
            '--node' => '1',
            '--calendar' => 'daily',
            '--command' => 'php artisan report:send',
        ], ...$profileMissing],
        'schedule:list' => [[], ...$profileMissing],
        'schedule:logs' => [[
            'schedule' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], ...$profileMissing],
        'schedule:destroy' => [[
            'schedule' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], ...$profileMissing],
        'schedule:run' => [[
            'schedule' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], ...$profileMissing],
        'schedule:show' => [[
            'schedule' => '0198e15c-bf97-7c23-8f1f-61b8fe67a844',
        ], ...$profileMissing],
        'schedule:update' => [[
            'name' => 'daily-report',
            '--project' => '1',
            '--for' => 'production',
            '--calendar' => 'daily',
            '--command' => 'php artisan report:send',
        ], ...$profileMissing],
        'self-update' => [[], ...$profileMissing],
        'task:status' => [[], ...$profileMissing],
        'tool:adopt' => [
            ['package' => 'jq', '--node' => '1', '--manager' => 'apt'],
            ...$profileMissing,
        ],
        'tool:converge' => [['--node' => '1'], ...$profileMissing],
        'tool:install' => [
            ['package' => 'curl', '--node' => '1', '--manager' => 'apt'],
            ...$profileMissing,
        ],
        'tool:apt-repository-add' => [['--node' => '1', '--name' => 'vendor', '--definition' => '{}'], ...$profileMissing],
        'tool:apt-repository-list' => [['--node' => '1'], ...$profileMissing],
        'tool:apt-repository-remove' => [['repository' => '1'], ...$profileMissing],
        'tool:apt-repository-show' => [['repository' => '1'], ...$profileMissing],
        'tool:list' => [['--node' => '1'], ...$profileMissing],
        'tool:manager:list' => [['--node' => '1'], ...$profileMissing],
        'tool:mode' => [[], ...$profileMissing],
        'tool:mode:set' => [['mode' => 'file'], ...$profileMissing],
        'tool:remove' => [['tool' => '1'], ...$profileMissing],
        'tool:scan' => [['--node' => '1'], ...$profileMissing],
        'tool:show' => [['tool' => '1'], ...$profileMissing],
        'tool:update' => [['tool' => '1'], ...$profileMissing],
        'websocket:app:create' => [['name' => 'hauzer'], ...$profileMissing],
        'websocket:app:destroy' => [['name' => 'hauzer', '--force' => true], ...$profileMissing],
        'websocket:app:list' => [[], ...$profileMissing],
        'websocket:app:rotate' => [['name' => 'hauzer', '--force' => true], ...$profileMissing],
        'websocket:app:show' => [['name' => 'hauzer'], ...$profileMissing],
        'websocket:operation:show' => [['id' => '33333333-3333-4333-8333-333333333333'], ...$profileMissing],
        'websocket:sync' => [[], ...$profileMissing],
    ];
    $visibleCommandNames = ExtensionCommandVisibility::duringListing(static fn (): array => collect(app(Kernel::class)->all())
        ->reject(static fn (Command $command): bool => $command->isHidden())
        ->except(['extension:list'])
        ->keys()
        ->sort()
        ->values()
        ->all());

    expect(array_keys($cases))->toEqualCanonicalizing($visibleCommandNames);

    foreach ($cases as $command => $case) {
        $arguments = $case[0];
        $code = $case['code'];
        $message = $case['message'];
        $expectedPayload = [
            'error' => [
                'code' => $code,
                'message' => $message,
                'request_id' => null,
            ],
        ];

        $exitCode = Artisan::call($command, [...$arguments, '--json' => true]);
        $output = trim(Artisan::output());

        expect($exitCode)->toBe(Command::FAILURE);
        expect($output)
            ->toBe(json_encode($expectedPayload, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES))
            ->not->toContain('validation-secret');
        expect(json_decode($output, associative: true, flags: JSON_THROW_ON_ERROR))
            ->toBe($expectedPayload);
        expect($mock->getLastPendingRequest())->toBeNull();
    }

    MockClient::destroyGlobal();
});

/**
 * @return list<string>
 */
function cli_command_vocabulary_page(): string
{
    $page = file_get_contents(base_path('../../docs/reference/cli-command-vocabulary.md'));

    expect($page)->toBeString();

    return (string) $page;
}

/**
 * The first column of each table row under a heading, mapped to the backticked values in its second column.
 *
 * @return array<string, list<string>>
 */
function cli_command_vocabulary_rows(string $page, string $heading): array
{
    $start = strpos($page, $heading."\n");

    expect($start)->not->toBeFalse();

    $section = substr($page, (int) $start + strlen($heading));
    $next = strpos($section, "\n## ");
    $section = $next === false ? $section : substr($section, 0, $next);
    $rows = [];

    foreach (explode("\n", $section) as $line) {
        if (preg_match('/^\| `([^`]+)` \|([^|]*)\|/', $line, $cells) !== 1) {
            continue;
        }

        preg_match_all('/`([^`]+)`/', $cells[2], $values);
        $actions = $values[1];
        sort($actions);
        $rows[$cells[1]] = $actions;
    }

    expect($rows)->not->toBeEmpty();

    return $rows;
}

/**
 * Visible Orbit product commands by name.
 *
 * @return array<string, Command>
 */
function cli_reference_commands(): array
{
    return collect(app(Kernel::class)->all())
        ->filter(static fn (Command $command): bool => str_starts_with($command::class, 'App\\Commands\\') && ! $command->isHidden())
        ->sortKeys()
        ->all();
}

/**
 * Each command page in docs/cli/<family>, keyed by the command its `orbit <command>` title names.
 *
 * @return array<string, string>
 */
function cli_reference_pages(): array
{
    $pages = [];

    foreach (glob(base_path('../../docs/cli/*/*.mdx')) ?: [] as $path) {
        $contents = (string) file_get_contents($path);
        if (preg_match('/\A---\ntitle: "orbit (\S+)(?: --[^"\n]+)?"\n/', $contents, $title) === 1) {
            $pages[$title[1]] = $contents;
        }
    }

    return $pages;
}

function orbitProductCommandNames(): array
{
    return collect(app(Kernel::class)->all())
        ->filter(static fn (Command $command): bool => str_starts_with($command::class, 'App\\Commands\\'))
        ->keys()
        ->sort()
        ->values()
        ->all();
}

it('refuses a malformed lifecycle timeout before contacting the Gateway', function (string $command): void {
    MockClient::destroyGlobal();
    $this->artisan($command, ['name' => 'install', '--project' => '1', '--command' => 'true', '--timeout' => 'invalid', '--json' => true])
        ->expectsOutputToContain('lifecycle_step.timeout_invalid')
        ->assertFailed();
})->with(['instance:setup-step:create', 'instance:setup-step:update', 'instance:teardown-step:create', 'instance:teardown-step:update']);

it('refuses a malformed lifecycle rebalance before contacting the Gateway', function (string $command, string $rebalance): void {
    MockClient::destroyGlobal();
    $this->artisan($command, ['name' => 'install', '--project' => '1', '--command' => 'true', '--rebalance' => [$rebalance], '--json' => true])
        ->expectsOutputToContain('lifecycle_step.rebalance_invalid')
        ->assertFailed();
})->with(['instance:setup-step:create', 'instance:teardown-step:update'])->with(['build-assets', 'build-assets=slow', '=360']);

it('does not register removed Instance path proxy commands', function (string $operation): void {
    expect(app(Kernel::class)->all())->not->toHaveKey('instance:path-proxy:'.$operation);
})->with(['set', 'show', 'unset']);

it('keeps trusted automatic starts on API and MCP while CLI deploys remain manual', function (): void {
    expect(app(Kernel::class)->all())->not->toHaveKey('instance:deploy:automatic');
});

it('removes retired teardown commands and vocabulary exceptions', function (): void {
    $commands = $this->app->make(Kernel::class)->all();

    expect(array_keys($commands))->not->toContain('ai-router:teardown', 'vault:teardown')
        ->and(CommandVocabulary::allowsCommand('ai-router:destroy'))->toBeTrue()
        ->and(CommandVocabulary::allowsCommand('vault:destroy'))->toBeTrue()
        ->and(CommandVocabulary::allowsCommand('ai-router:teardown'))->toBeFalse()
        ->and(CommandVocabulary::allowsCommand('vault:teardown'))->toBeFalse();
});

it('registers only the new automatic release family', function (): void {
    $commands = app(Kernel::class)->all();

    foreach (['status', 'enable', 'disable', 'resume'] as $action) {
        expect($commands)->toHaveKey('gateway:auto-release:'.$action)
            ->not->toHaveKey('gateway:release:auto:'.$action);
    }
});

it('applies mail without confirmation in JSON and noninteractive human mode', function (bool $json): void {
    app(GatewayConfigRepository::class)->add(new GatewayProfile('test', 'https://10.44.0.1', '/unused-ca'));
    $result = ['mail' => ['status' => 'unchanged', 'ports' => [1025, 2525]], 'mailer' => ['status' => 'left_as_written', 'lines' => [2]]];
    $final = ['id' => 901, 'kind' => 'instance.mail_update', 'target_type' => 'instance', 'target_id' => 501,
        'status' => 'succeeded', 'sequence' => 2, 'poll_after_seconds' => null, 'result' => $result];
    $mock = MockClient::global([
        UpdateInstanceMailRequest::class => MockResponse::make(['data' => $final], 202),
        ShowRealtimeRequest::class => MockResponse::make([], 503),
        ShowOperationRequest::class => MockResponse::make(['data' => $final]),
    ]);
    $exit = Artisan::call('instance:mail:update', ['instance' => 501, '--json' => $json, '--no-interaction' => true]);
    $output = trim(Artisan::output());
    expect($exit)->toBe(0)->and($output)->not->toContain('MAIL_PASSWORD=', 'Confirm');
    if ($json) {
        expect(json_decode($output, true, flags: JSON_THROW_ON_ERROR)['result'])->toBe($result);
    } else {
        expect($output)->toContain('Mailer: left_as_written (line 2).');
    }
    $mock->assertSent(fn ($request): bool => $request instanceof UpdateInstanceMailRequest
        && $request->resolveEndpoint() === '/api/v1/instances/501/mail' && $request->body()->all() === []
        && is_string($request->headers()->get('Idempotency-Key')));
    MockClient::destroyGlobal();
})->with([true, false]);

it('preserves the typed mail Operation receipt and request correlation at the SDK boundary', function (): void {
    $requestId = '0198e15c-bf97-7c23-8f1f-61b8fe67a846';
    $request = new UpdateInstanceMailRequest(501, 'mail-repair-proof');
    $mock = new MockClient([$request::class => MockResponse::make([
        'data' => ['id' => 901, 'kind' => 'instance.mail_update', 'target_type' => 'instance', 'target_id' => 501,
            'status' => 'queued', 'sequence' => 1, 'steps' => []],
        'meta' => ['request_id' => $requestId],
    ], 202)]);
    $connector = new GatewayConnector('https://gateway.example.test');
    $connector->withMockClient($mock);
    $result = $connector->send($request)->dto();
    expect($result)->toBeInstanceOf(OperationResponse::class)
        ->and($result->id)->toBe(901)->and($result->kind)->toBe('instance.mail_update')
        ->and($result->requestId)->toBe($requestId)
        ->and($mock->getLastPendingRequest()?->headers()->get('Idempotency-Key'))->toBe('mail-repair-proof')
        ->and($request->resolveEndpoint())->toBe('/api/v1/instances/501/mail')->and($request->body()->all())->toBe([]);
});

it('renders the final restore Operation in JSON and preserves the retry key', function (): void {
    $home = sys_get_temp_dir().'/orbit-restore-operation-'.bin2hex(random_bytes(8));
    config(['orbit.home' => $home]);
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://gateway.test', caPath: '/unused/root.pem'));
    $final = ['data' => [
        'id' => 42, 'kind' => 'instance.restore', 'target_type' => 'instance', 'target_id' => 17,
        'input' => ['instance_id' => 17], 'status' => 'succeeded', 'sequence' => 5,
        'current_step' => null, 'failed_step' => null, 'error_code' => null,
        'result' => ['outcome' => 'succeeded', 'instance_id' => 17, 'restored' => true],
        'cancel_requested' => false, 'attempts' => 1, 'triggered_by' => 'operator',
        'created_at' => '2026-10-28T10:00:00+00:00', 'started_at' => '2026-10-28T10:00:01+00:00',
        'finished_at' => '2026-10-28T10:00:02+00:00', 'poll_after_seconds' => null,
    ], 'meta' => []];
    $mock = MockClient::global([
        ShowRealtimeRequest::class => MockResponse::make(['data' => ['url' => null, 'key' => null, 'channel' => 'orbit'], 'meta' => []]),
        RestoreInstanceRequest::class => MockResponse::make($final, 202),
        ShowOperationRequest::class => MockResponse::make($final),
    ]);
    try {
        $exit = Artisan::call('instance:restore', ['instance' => '17', '--json' => true, '--idempotency-key' => 'restore-proof']);
        $output = json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR);
        expect($exit)->toBe(0)->and($output['kind'])->toBe('instance.restore')
            ->and($output['status'])->toBe('succeeded')->and($output['result']['restored'])->toBeTrue();
        $mock->assertSent(fn (Request $request): bool => $request instanceof RestoreInstanceRequest && $request->headers()->get('Idempotency-Key') === 'restore-proof');
    } finally {
        MockClient::destroyGlobal();
        new Filesystem()->deleteDirectory($home);
    }
});

it('unregisters with --yes, follows the Operation and preserves the retry key', function (): void {
    $home = sys_get_temp_dir().'/orbit-unregister-operation-'.bin2hex(random_bytes(8));
    config(['orbit.home' => $home]);
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://gateway.test', caPath: '/unused/root.pem'));
    $final = ['data' => [
        'id' => 44, 'kind' => 'instance.unregister', 'target_type' => 'instance', 'target_id' => 17,
        'input' => ['instance_id' => 17], 'status' => 'succeeded', 'sequence' => 5,
        'current_step' => null, 'failed_step' => null, 'error_code' => null,
        'result' => ['removed' => true],
        'cancel_requested' => false, 'attempts' => 1, 'triggered_by' => 'operator',
        'created_at' => '2026-11-16T10:00:00+00:00', 'started_at' => '2026-11-16T10:00:01+00:00',
        'finished_at' => '2026-11-16T10:00:02+00:00', 'poll_after_seconds' => null,
    ], 'meta' => []];
    $mock = MockClient::global([
        ShowRealtimeRequest::class => MockResponse::make(['data' => ['url' => null, 'key' => null, 'channel' => 'orbit'], 'meta' => []]),
        UnregisterInstanceRequest::class => MockResponse::make($final, 202),
        ShowOperationRequest::class => MockResponse::make($final),
    ]);
    try {
        $exit = Artisan::call('instance:unregister', ['instance' => '17', '--yes' => true, '--json' => true, '--idempotency-key' => 'unregister-proof']);
        $output = json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR);
        expect($exit)->toBe(0)->and($output['kind'])->toBe('instance.unregister')
            ->and($output['status'])->toBe('succeeded')->and($output['result']['removed'])->toBeTrue();
        $mock->assertSent(fn (Request $request): bool => $request instanceof UnregisterInstanceRequest && $request->headers()->get('Idempotency-Key') === 'unregister-proof'
            && $request->resolveEndpoint() === '/api/v1/instances/17/unregister');
        $mock->assertNotSent(ShowInstanceRequest::class);
    } finally {
        MockClient::destroyGlobal();
        new Filesystem()->deleteDirectory($home);
    }
});

it('refuses missing and invalid unregister IDs as structured errors without transport', function (array $input): void {
    $mock = MockClient::global([]);
    try {
        $exit = Artisan::call('instance:unregister', [...$input, '--yes' => true, '--json' => true]);
        $output = json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR);
        expect($exit)->toBe(1)->and($output['error']['code'])->toBe('instance.id_invalid');
        $mock->assertNothingSent();
    } finally {
        MockClient::destroyGlobal();
    }
})->with([[[]], [['instance' => '0']], [['instance' => 'garbage']]]);

it('renders the final complete Operation in JSON and preserves the retry key', function (): void {
    $home = sys_get_temp_dir().'/orbit-complete-operation-'.bin2hex(random_bytes(8));
    config(['orbit.home' => $home]);
    app(GatewayConfigRepository::class)->add(new GatewayProfile(name: 'test', url: 'https://gateway.test', caPath: '/unused/root.pem'));
    $final = ['data' => [
        'id' => 43, 'kind' => 'instance.complete', 'target_type' => 'instance', 'target_id' => 17,
        'input' => ['instance_id' => 17], 'status' => 'failed', 'sequence' => 5,
        'current_step' => null, 'failed_step' => 'clone-check', 'error_code' => 'instance.container_process_inactive',
        'result' => ['outcome' => 'failed', 'instance_id' => 17, 'ready' => false, 'failed_step' => 'check',
            'recovery' => ['state' => 'retained_for_retry', 'retry' => ['command' => 'instance:complete', 'instance_id' => 17]]],
        'cancel_requested' => false, 'attempts' => 1, 'triggered_by' => 'operator',
        'created_at' => '2026-11-13T23:00:00+00:00', 'started_at' => '2026-11-13T23:00:01+00:00',
        'finished_at' => '2026-11-13T23:00:20+00:00', 'poll_after_seconds' => null,
    ], 'meta' => []];
    $mock = MockClient::global([
        ShowRealtimeRequest::class => MockResponse::make(['data' => ['url' => null, 'key' => null, 'channel' => 'orbit'], 'meta' => []]),
        CompleteInstanceRequest::class => MockResponse::make($final, 202),
        ShowOperationRequest::class => MockResponse::make($final),
    ]);
    try {
        $exit = Artisan::call('instance:complete', ['instance' => '17', '--json' => true, '--idempotency-key' => 'complete-proof']);
        $output = json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR);
        expect($exit)->toBe(1)->and($output['kind'])->toBe('instance.complete')
            ->and($output['status'])->toBe('failed')->and($output['result']['recovery']['retry']['command'])->toBe('instance:complete');
        $mock->assertSent(fn (Request $request): bool => $request instanceof CompleteInstanceRequest && $request->headers()->get('Idempotency-Key') === 'complete-proof'
            && $request->resolveEndpoint() === '/api/v1/instances/17/complete');
    } finally {
        MockClient::destroyGlobal();
        new Filesystem()->deleteDirectory($home);
    }
});

it('refuses missing and invalid complete IDs as structured errors without transport', function (array $input): void {
    $mock = MockClient::global([]);
    try {
        $exit = Artisan::call('instance:complete', [...$input, '--json' => true]);
        $output = json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR);
        expect($exit)->toBe(1)->and($output['error']['code'])->toBe('instance.id_invalid');
        $mock->assertNothingSent();
    } finally {
        MockClient::destroyGlobal();
    }
})->with([[[]], [['instance' => '0']], [['instance' => 'garbage']]]);

it('refuses missing and invalid IDs as structured errors without transport', function (array $input): void {
    $mock = MockClient::global([]);
    try {
        $exit = Artisan::call('instance:restore', [...$input, '--json' => true]);
        $output = json_decode(Artisan::output(), true, flags: JSON_THROW_ON_ERROR);
        expect($exit)->toBe(1)->and($output['error']['code'])->toBe('instance.id_invalid');
        $mock->assertNothingSent();
    } finally {
        MockClient::destroyGlobal();
    }
})->with([[[]], [['instance' => '0']], [['instance' => 'garbage']]]);

it('registers Conn push credentials commands behind the conn extension with expected options', function (): void {
    $commands = app(Kernel::class)->all();

    expect($commands)->toHaveKeys(['conn:push-credentials:set', 'conn:push-credentials:show'])
        ->and(CommandVocabulary::allowsCommand('conn:push-credentials:set'))->toBeTrue()
        ->and(CommandVocabulary::allowsCommand('conn:push-credentials:show'))->toBeTrue();

    $set = $commands['conn:push-credentials:set'];
    $show = $commands['conn:push-credentials:show'];

    expect($set)->toBeInstanceOf(GatedExtensionCommand::class)
        ->and($set->extensionSlug())->toBe('conn')
        ->and(array_keys($set->getDefinition()->getOptions()))->toContain('key-id', 'team-id', 'json')
        ->and($show)->toBeInstanceOf(GatedExtensionCommand::class)
        ->and($show->extensionSlug())->toBe('conn')
        ->and(array_keys($show->getDefinition()->getOptions()))->toContain('json');
});
