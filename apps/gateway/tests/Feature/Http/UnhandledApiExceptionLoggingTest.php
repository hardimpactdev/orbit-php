<?php

declare(strict_types=1);

use App\Infrastructure\Logging\UnhandledApiExceptionLogger;
use Illuminate\Contracts\Debug\ExceptionHandler;
use Illuminate\Database\QueryException;
use Illuminate\Foundation\Exceptions\Handler;
use Illuminate\Log\Events\MessageLogged;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Facades\Route;
use Illuminate\Support\Str;
use Symfony\Component\HttpKernel\Exception\ServiceUnavailableHttpException;

it('logs exception class, redacted message, and file:line without secrets or request body on 500 gateway.unhandled', function (): void {
    $entries = [];
    Log::listen(static function (MessageLogged $event) use (&$entries): void {
        if ($event->level === 'error' && $event->message === UnhandledApiExceptionLogger::LogMessage) {
            $entries[] = $event->context;
        }
    });

    $throwLine = 0;
    Route::post('/api/v1/_test/unhandled-secret', static function () use (&$throwLine): never {
        $throwLine = __LINE__ + 1;
        throw new RuntimeException(
            "Upstream failed with Bearer eyJhbGciOiJIUzI1NiJ9.secretpayload and https://alice:topsecretpass@db.internal/app and ghs_1234567890abcdef1234567890\npassword=my-db-pass",
        );
    })->name('test:unhandled:secret');

    $requestId = (string) Str::uuid();
    $bodySecret = 'body-only-secret-value-987654';
    $querySecret = 'query-only-secret-value-123456';

    $this->postJson(
        '/api/v1/_test/unhandled-secret?api_token='.$querySecret,
        ['payload' => $bodySecret],
        ['X-Orbit-Request-Id' => $requestId],
    )
        ->assertInternalServerError()
        ->assertHeader('X-Orbit-Request-Id', $requestId)
        ->assertJsonPath('error.code', 'gateway.unhandled')
        ->assertJsonPath('error.message', 'The gateway could not complete the request.');

    expect($entries)->toHaveCount(1);
    $context = $entries[0];
    $encoded = json_encode($context, JSON_THROW_ON_ERROR);

    expect($context['request_id'])->toBe($requestId)
        ->and($context['method'])->toBe('POST')
        ->and($context['route'])->toBe('test:unhandled:secret')
        ->and($context['path'])->toBe('api/v1/_test/unhandled-secret')
        ->and($context['status'])->toBe(500)
        ->and($context['exception_class'])->toBe(RuntimeException::class)
        ->and($context['location'])->toBe('tests/Feature/Http/UnhandledApiExceptionLoggingTest.php:'.$throwLine)
        ->and($context['message'])->toContain('Upstream failed with Bearer [REDACTED]')
        ->and($context['message'])->toContain('https://[REDACTED]@db.internal/app')
        ->and($context['message'])->not->toContain("\n")
        ->and($encoded)->not->toContain('eyJhbGciOiJIUzI1NiJ9.secretpayload')
        ->and($encoded)->not->toContain('topsecretpass')
        ->and($encoded)->not->toContain('ghs_1234567890abcdef1234567890')
        ->and($encoded)->not->toContain('my-db-pass')
        ->and($encoded)->not->toContain($bodySecret)
        ->and($encoded)->not->toContain($querySecret);
});

it('omits SQL statements and bound values when logging QueryException in the catch-all', function (): void {
    $entries = [];
    Log::listen(static function (MessageLogged $event) use (&$entries): void {
        if ($event->level === 'error' && $event->message === UnhandledApiExceptionLogger::LogMessage) {
            $entries[] = $event->context;
        }
    });

    $bindingSecret = 'bound-parameter-secret-xyz';
    $throwLine = 0;
    Route::post('/api/v1/_test/unhandled-query', static function () use ($bindingSecret, &$throwLine): never {
        $pdo = new PDOException('SQLSTATE[HY000]: General error: 5 database is locked');
        $throwLine = __LINE__ + 1;
        throw new QueryException('sqlite', 'insert into settings (key, value) values (?, ?)', ['secret_key', $bindingSecret], $pdo);
    })->name('test:unhandled:query');

    $requestId = (string) Str::uuid();
    $this->postJson('/api/v1/_test/unhandled-query', ['value' => $bindingSecret], ['X-Orbit-Request-Id' => $requestId])
        ->assertInternalServerError()
        ->assertJsonPath('error.code', 'gateway.unhandled');

    expect($entries)->toHaveCount(1);
    $context = $entries[0];
    $encoded = json_encode($context, JSON_THROW_ON_ERROR);

    expect($context['exception_class'])->toBe(QueryException::class)
        ->and($context['message'])->toBe('SQLSTATE[HY000]: General error: 5 database is locked')
        ->and($context['location'])->toBe('tests/Feature/Http/UnhandledApiExceptionLoggingTest.php:'.$throwLine)
        ->and($encoded)->not->toContain($bindingSecret)
        ->and($encoded)->not->toContain('insert into settings');
});

it('logs 500 gateway.unhandled exceptions even when default exception reporting ignores them', function (): void {
    $entries = [];
    Log::listen(static function (MessageLogged $event) use (&$entries): void {
        if ($event->level === 'error' && $event->message === UnhandledApiExceptionLogger::LogMessage) {
            $entries[] = $event->context;
        }
    });

    $handler = app(ExceptionHandler::class);
    expect($handler)->toBeInstanceOf(Handler::class);
    $handler->ignore(OverflowException::class);

    $throwLine = 0;
    Route::get('/api/v1/_test/unhandled-ignored', static function () use (&$throwLine): never {
        $throwLine = __LINE__ + 1;
        throw new OverflowException('Counter overflow while reading state.');
    })->name('test:unhandled:ignored');

    $this->getJson('/api/v1/_test/unhandled-ignored')
        ->assertInternalServerError()
        ->assertJsonPath('error.code', 'gateway.unhandled');

    expect($entries)->toHaveCount(1)
        ->and($entries[0]['status'])->toBe(500)
        ->and($entries[0]['exception_class'])->toBe(OverflowException::class)
        ->and($entries[0]['message'])->toBe('Counter overflow while reading state.')
        ->and($entries[0]['location'])->toBe('tests/Feature/Http/UnhandledApiExceptionLoggingTest.php:'.$throwLine);
});

it('logs 5xx HttpExceptions rendered by the catch-all', function (): void {
    $entries = [];
    Log::listen(static function (MessageLogged $event) use (&$entries): void {
        if ($event->level === 'error' && $event->message === UnhandledApiExceptionLogger::LogMessage) {
            $entries[] = $event->context;
        }
    });

    $throwLine = 0;
    Route::get('/api/v1/_test/unhandled-503', static function () use (&$throwLine): never {
        $throwLine = __LINE__ + 1;
        throw new ServiceUnavailableHttpException(null, 'Upstream backend unavailable.');
    })->name('test:unhandled:503');

    $this->getJson('/api/v1/_test/unhandled-503')
        ->assertStatus(503)
        ->assertJsonPath('error.code', 'gateway.unhandled');

    expect($entries)->toHaveCount(1)
        ->and($entries[0]['status'])->toBe(503)
        ->and($entries[0]['exception_class'])->toBe(ServiceUnavailableHttpException::class)
        ->and($entries[0]['message'])->toBe('Upstream backend unavailable.')
        ->and($entries[0]['location'])->toBe('tests/Feature/Http/UnhandledApiExceptionLoggingTest.php:'.$throwLine);
});

it('keeps 4xx catch-all responses silent', function (): void {
    $entries = [];
    Log::listen(static function (MessageLogged $event) use (&$entries): void {
        if ($event->message === UnhandledApiExceptionLogger::LogMessage) {
            $entries[] = $event->context;
        }
    });

    Route::get('/api/v1/_test/get-only', static fn (): array => ['ok' => true])->name('test:get-only');

    $this->deleteJson('/api/v1/_test/get-only')
        ->assertStatus(405)
        ->assertJsonPath('error.code', 'gateway.unhandled');

    expect($entries)->toBe([]);
});

it('truncates long exception messages and still renders 500 if logging throws', function (): void {
    $entries = [];
    Log::listen(static function (MessageLogged $event) use (&$entries): void {
        if ($event->level === 'error' && $event->message === UnhandledApiExceptionLogger::LogMessage) {
            $entries[] = $event->context;
        }
    });

    Route::get('/api/v1/_test/unhandled-long', static function (): never {
        throw new RuntimeException(str_repeat('a', 800));
    })->name('test:unhandled:long');

    $this->getJson('/api/v1/_test/unhandled-long')
        ->assertInternalServerError()
        ->assertJsonPath('error.code', 'gateway.unhandled');

    expect($entries)->toHaveCount(1)
        ->and(strlen((string) $entries[0]['message']))->toBeLessThanOrEqual(503)
        ->and($entries[0]['message'])->toEndWith('...');

    Log::listen(static function (MessageLogged $event): void {
        if ($event->message === UnhandledApiExceptionLogger::LogMessage) {
            throw new RuntimeException('log sink failed');
        }
    });

    $this->getJson('/api/v1/_test/unhandled-long')
        ->assertInternalServerError()
        ->assertJsonPath('error.code', 'gateway.unhandled');
});
