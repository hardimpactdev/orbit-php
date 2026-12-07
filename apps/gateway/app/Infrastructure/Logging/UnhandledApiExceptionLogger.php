<?php

declare(strict_types=1);

namespace App\Infrastructure\Logging;

use App\Infrastructure\Activity\CommandActivityInputSanitizer;
use Illuminate\Database\QueryException;
use Illuminate\Http\Request;
use Illuminate\Routing\Route;
use Illuminate\Support\Facades\Log;
use Illuminate\Support\Str;
use Throwable;

/**
 * Logs a structured, redacted diagnostic record whenever the API catch-all renders a 5xx
 * `gateway.unhandled` response, without secrets or request bodies.
 */
final readonly class UnhandledApiExceptionLogger
{
    private const int MaxMessageLength = 500;

    public const string LogMessage = 'Unhandled API exception.';

    public function __construct(private CommandActivityInputSanitizer $sanitizer) {}

    public function log(Throwable $exception, Request $request, int $status): void
    {
        if ($status < 500) {
            return;
        }

        try {
            $route = $request->route();

            Log::error(self::LogMessage, [
                'request_id' => $this->requestId($request),
                'method' => $request->method(),
                'route' => $route instanceof Route ? $route->getName() : null,
                'path' => $request->path(),
                'status' => $status,
                'exception_class' => $exception::class,
                'message' => $this->sanitizedMessage($exception),
                'location' => $this->location($exception),
            ]);
        } catch (Throwable) {
            // A logging failure must not replace the API error response.
        }
    }

    private function requestId(Request $request): ?string
    {
        $requestId = $request->attributes->get('orbit.request_id');

        if (is_string($requestId) && $requestId !== '') {
            return $requestId;
        }

        $header = $request->header('X-Orbit-Request-Id');

        return is_string($header) && $header !== '' ? $header : null;
    }

    private function sanitizedMessage(Throwable $exception): string
    {
        if ($exception instanceof QueryException) {
            $previous = $exception->getPrevious();
            $raw = $previous instanceof Throwable
                ? $previous->getMessage()
                : (preg_replace('/\s*\((?:Connection|SQL):.*\z/s', '', $exception->getMessage()) ?? '');
        } else {
            $raw = $exception->getMessage();
        }

        $redacted = $this->sanitizer->redactText($raw);
        $singleLine = trim(preg_replace('/[\r\n]+/', ' ', $redacted) ?? $redacted);

        return Str::limit($singleLine, self::MaxMessageLength);
    }

    private function location(Throwable $exception): string
    {
        $file = str_replace('\\', '/', $exception->getFile());
        $base = base_path();
        $roots = array_values(array_unique(array_filter([
            rtrim(str_replace('\\', '/', $base), '/'),
            rtrim(str_replace('\\', '/', realpath($base) ?: $base), '/'),
        ])));

        foreach ($roots as $root) {
            if (str_starts_with($file, $root.'/')) {
                $file = substr($file, strlen($root) + 1);
                break;
            }
        }

        return "{$file}:{$exception->getLine()}";
    }
}
