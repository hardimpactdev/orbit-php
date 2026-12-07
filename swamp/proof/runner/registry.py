"""The registry of case steps. Each step is declared where it is written, so no shared list names every step.

A step in `steps.py` or in a module of `step_ops/` declares itself with `@registry.step(name, phases, required, optional, ...)`
on its function, or with `registry.register(name, function, ...)` when a factory makes the function or the step is not built
yet (None).
`lock` says how the planner places its case: `global` holds the whole fleet (no other case shares it), `read` changes
nothing, so readers share a Node; None leaves it to the case's other steps. `names_node` says that the step names the Node it
works on under `on` or `node`. `expand` names the keys whose list value means one step per item.
`binds` returns the names a step saves from its arguments, when it supplies placeholders.
Format: docs/reference/verification-cases.

`spec.py` reads the registry through `table()` and needs no fleet. `table()` imports `steps`, which imports every module
of `step_ops/` in name order, so the registry is the same whatever imports it first.
"""
from dataclasses import dataclass

LOCKS = (None, 'global', 'read')


@dataclass(frozen=True)
class Step:
    name: str
    phases: tuple
    required: frozenset
    optional: frozenset
    lock: object
    names_node: bool
    expand: tuple
    function: object
    binds: object


STEPS = {}


class RegistryError(Exception):
    pass


def register(name, function, phases, required=(), optional=(), lock=None, names_node=False, expand=(), binds=None):
    """Declare one step; `function` None declares a step that is not built yet. A second declaration of a name fails, so two
    modules cannot both own it."""
    if name in STEPS:
        raise RegistryError(f'step {name} is declared twice')
    if not isinstance(phases, tuple) or not phases:
        raise RegistryError(f'step {name}: phases must be a nonempty tuple')
    if lock not in LOCKS:
        raise RegistryError(f'step {name}: lock must be one of {LOCKS}')
    if not set(expand) <= set(required) | set(optional):
        raise RegistryError(f'step {name}: expand names keys the step does not take')
    STEPS[name] = Step(name, phases, frozenset(required), frozenset(optional), lock, bool(names_node), tuple(expand), function, binds)
    return function


def step(name, phases, required=(), optional=(), lock=None, names_node=False, expand=(), binds=None):
    """Decorator form of `register` for a plain step function."""
    def declare(function):
        return register(name, function, phases, required, optional, lock, names_node, expand, binds)
    return declare


def table():
    """Every declared step by name, after `steps` and all of `step_ops/` are imported."""
    import steps  # noqa: F401  (importing it declares every step)

    return STEPS


def locked(lock):
    """The names of the steps with this lock."""
    return {name for name, item in table().items() if item.lock == lock}


def naming_node():
    """The names of the steps that name their Node under `on` or `node`."""
    return {name for name, item in table().items() if item.names_node}
