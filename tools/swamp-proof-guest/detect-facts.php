<?php

declare(strict_types=1);

// Test support only. Runs inside the nested Gateway, never installed in a release (swamp/proof/runner/steps.py `detect_*` steps of
// the project:maintenance:inspect proof). One JSON document on stdin, one JSON line on stdout. No key or token is printed.
//
// Case inputs (labelled in the cases file, never product setup):
//   {"app": {"plant": "<public key path>"}}   Orbit's GitHub App as the stub forge knows it: App 4242 with a key pair made here; the
//                                             private key goes into the Gateway's own GitHubAppStore, the public half to the path for
//                                             the stub. The App settings held before are kept aside (0600) for `restore`.
//   {"app": {"clear": true}}                  no App credentials at all (a Gateway whose App was removed)
//   {"app": {"restore": true}}                puts the App settings held before the first plant back
//   {"project": {"id", "repository", "branch", "check"}}
//                                             the fixture Project as a row with that ID (the checked-in policy names it), maintenance
//                                             off: the case turns it on through the product API
//   {"age": {"project", "registry_days", "facts": [{"ecosystem", "name", "days"}]}}
//                                             an inspection whose registry check and some package facts are that many days old
//                                             (historical data, as a day passing leaves it)
// Reads:
//   {"read": {"project": <id>}}              the Project's inspection row and the registry facts cache
use App\Domain\GitHub\GitHubAppCredentials;
use App\Domain\GitHub\GitHubAppStore;
use App\Models\Project;
use Illuminate\Contracts\Console\Kernel;
use Illuminate\Support\Facades\DB;

require __DIR__.'/../../apps/gateway/vendor/autoload.php';
$app = require __DIR__.'/../../apps/gateway/bootstrap/app.php';
$app->make(Kernel::class)->bootstrap();
$input = json_decode(stream_get_contents(STDIN), true, flags: JSON_THROW_ON_ERROR);

// The runner's detect_stub makes this directory, owned by the managed user this helper runs as.
const HELD = '/var/lib/orbit-proof/detect/app-held.json';

/** @return list<array<string, mixed>> */
function appRows(): array
{
    return DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'like', 'github.app%')
        ->get()->map(static fn (object $row): array => (array) $row)->all();
}

function appCredentials(array $request): array
{
    if (isset($request['plant'])) {
        if (! is_file(HELD)) {
            file_put_contents(HELD, json_encode(appRows(), JSON_THROW_ON_ERROR));
            chmod(HELD, 0600);
        }
        $key = openssl_pkey_new(['private_key_bits' => 2048, 'private_key_type' => OPENSSL_KEYTYPE_RSA]);
        openssl_pkey_export($key, $pem);
        $public = openssl_pkey_get_details($key)['key'];
        file_put_contents($request['plant'], $public);
        chmod($request['plant'], 0644);
        app(GitHubAppStore::class)->put(new GitHubAppCredentials(4242, 'orbit-proof', 'Orbit proof', 'orbit--proof', 'organization',
            'https://github.com/apps/orbit-proof', $pem));

        return ['app_id' => 4242];
    }
    if (($request['clear'] ?? false) === true) {
        app(GitHubAppStore::class)->delete();

        return ['cleared' => true];
    }
    if (($request['restore'] ?? false) === true) {
        if (! is_file(HELD)) {
            return ['restored' => false];
        }
        $rows = json_decode((string) file_get_contents(HELD), true, flags: JSON_THROW_ON_ERROR);
        DB::transaction(static function () use ($rows): void {
            DB::table('settings')->where('scope_type', 'gateway')->where('scope_id', 0)->where('key', 'like', 'github.app%')->delete();
            foreach ($rows as $row) {
                DB::table('settings')->insert($row);
            }
        });
        unlink(HELD);

        return ['restored' => true, 'rows' => count($rows)];
    }
    throw new InvalidArgumentException('unknown app request');
}

function project(array $request): array
{
    $project = Project::query()->find($request['id']);
    if ($project === null) {
        $project = new Project(['name' => 'detect-fixture', 'slug' => 'detect-fixture-'.$request['id'], 'repository_url' => $request['repository'],
            'default_branch' => $request['branch'], 'root' => '.', 'source_access' => 'github_app', 'task_check' => $request['check'], 'maintenance' => false]);
        $project->forceFill(['id' => $request['id']])->save();
    }

    return ['id' => $project->id, 'maintenance' => (bool) $project->maintenance];
}

function age(array $request): array
{
    $at = static fn (int $days): string => now()->utc()->subDays($days)->format('Y-m-d H:i:s');
    DB::table('project_inspections')->where('project_id', $request['project'])->update(['registry_checked_at' => $at($request['registry_days'])]);
    foreach ($request['facts'] ?? [] as $fact) {
        $row = DB::table('project_registry_facts')->where('ecosystem', $fact['ecosystem'])->where('name', $fact['name'])->first();
        if ($row === null) {
            throw new RuntimeException("no cached facts for {$fact['ecosystem']}:{$fact['name']}");
        }
        $facts = json_decode($row->facts, true, flags: JSON_THROW_ON_ERROR);
        $facts['fetchedAt'] = now()->utc()->subDays($fact['days'])->format('Y-m-d\TH:i:s.v\Z');
        DB::table('project_registry_facts')->where('id', $row->id)->update(['facts' => json_encode($facts, JSON_UNESCAPED_SLASHES), 'fetched_at' => $at($fact['days'])]);
    }

    return ['aged' => true];
}

function read(array $request): array
{
    $row = DB::table('project_inspections')->where('project_id', $request['project'])->first();
    $inspection = $row === null ? null : [
        'source_commit' => $row->source_commit,
        'manifests' => json_decode($row->manifests, true),
        'sources' => json_decode($row->sources, true),
        'targets' => json_decode($row->targets, true),
        'blocked' => json_decode($row->blocked, true),
        'inspected_at' => $row->inspected_at,
        'registry_checked_at' => $row->registry_checked_at,
    ];
    if ($inspection !== null) {
        $inspection['source_count'] = count($inspection['sources'] ?? []);
        $inspection['package_names'] = array_values(array_unique(array_merge(...array_map(
            static fn (array $source): array => array_column($source['packages'] ?? [], 'name'), $inspection['sources'] ?? [[]]))));
        sort($inspection['package_names']);
    }
    $facts = DB::table('project_registry_facts')->orderBy('ecosystem')->orderBy('name')->get()->map(static function (object $row): array {
        $facts = json_decode($row->facts, true);

        return ['key' => $row->ecosystem.':'.$row->name, 'fetched_at' => $row->fetched_at, 'versions' => array_column($facts['releases'] ?? [], 'version'),
            'advisories' => array_column($facts['advisories'] ?? [], 'id')];
    })->all();

    return ['inspection' => $inspection, 'facts' => $facts, 'fact_keys' => array_column($facts, 'key')];
}

// A failed request exits 1 with its error on stderr, so the runner never reads an error page as the answer.
try {
    $result = match (true) {
        isset($input['app']) => appCredentials($input['app']),
        isset($input['project']) => project($input['project']),
        isset($input['age']) => age($input['age']),
        isset($input['read']) => read($input['read']),
        default => throw new InvalidArgumentException('unknown request'),
    };
} catch (Throwable $error) {
    fwrite(STDERR, $error::class.': '.$error->getMessage()."\n");
    exit(1);
}
echo json_encode($result, JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES), "\n";
