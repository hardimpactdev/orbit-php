"""Each operation's own case steps, one module per operation: `<family>_<command>.py` (for example `instance_clone.py`).

A module declares its steps with `@registry.step(...)` and may use the helpers of `steps`. `steps` imports every module here
in name order, so a new operation adds a file and edits no shared list. Format: docs/reference/verification-cases.
"""
