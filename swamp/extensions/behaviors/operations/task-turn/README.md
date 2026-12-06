# Task turn data

This extension registers `@nckrtl/task-turn-data`, the public data shaping in
`tasks/turn.ts`. It ships no script and runs no command.

Its `checked` method reads a check receipt and exports the commit and tree to
push only when the check passed. No workflow calls it since the task check runs
on the Node's executor ([tasks](../../../../../docs/reference/tasks.md)).

The Pi turn workflow and the Pi loop workflows that ran it on task VMs are
removed ([old paths](../../../../../docs/reference/old-paths.md#the-pi-task-loop)).
