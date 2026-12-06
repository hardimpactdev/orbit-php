<?php

declare(strict_types=1);

namespace Orbit\Extensions\Vault\Http\Requests;

use App\Http\Requests\TopLevelJsonObjectInspector;
use Illuminate\Foundation\Http\FormRequest;
use Illuminate\Validation\ValidationException;
use UnexpectedValueException;

/** A sync takes no input, apart from an operator's confirmation of the removals a sync held back as a mass delete. */
final class SyncVaultRequest extends FormRequest
{
    /** @return array<string, list<mixed>> */
    public function rules(): array
    {
        return [
            'confirm_deletes' => ['sometimes', 'boolean:strict'],
        ];
    }

    public function confirmDeletes(): bool
    {
        return ($this->validated()['confirm_deletes'] ?? false) === true;
    }

    /** @return array<string, mixed> */
    public function validationData(): array
    {
        if (in_array(trim($this->getContent()), ['', '[]', '{}'], true)) {
            return [];
        }

        try {
            return app(TopLevelJsonObjectInspector::class)->inspect($this->getContent(), ['confirm_deletes']);
        } catch (UnexpectedValueException $exception) {
            throw ValidationException::withMessages(['body' => [$exception->getMessage()]]);
        }
    }
}
