<?php

declare(strict_types=1);

/**
 * Task VM capacity is counted in places (`task_places`, `ci_places`; docs/reference/compute-drivers.md#place-task-vms). Step names reach users
 * through operation:show and failed_step, so none of them says "slot". Internal workflow and class names may.
 */
it('names no workflow job or step after a slot', function (): void {
    $named = [];
    foreach (glob(dirname(base_path(), 2).'/swamp/workflows/*.yaml') ?: [] as $file) {
        preg_match_all('/^\s*- name: (.+)$/m', (string) file_get_contents($file), $names);
        foreach ($names[1] as $name) {
            if (preg_match('/\bslots?\b/i', $name) === 1) {
                $named[] = basename($file).': '.$name;
            }
        }
    }

    expect($named)->toBe([]);
});
