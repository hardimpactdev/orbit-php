<?php

declare(strict_types=1);

use Illuminate\Support\Facades\Artisan;

it('withdraws both T3 restart CLI commands', function (): void {
    expect(Artisan::all())
        ->not->toHaveKey('conn:environment-restart')
        ->not->toHaveKey('conn:node-environments-restart');
});
