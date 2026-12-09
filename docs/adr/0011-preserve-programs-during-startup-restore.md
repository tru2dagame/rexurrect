# Preserve programs during startup restore

Rex can start a program again in its original block when a server restarts.
Replacing the whole session at startup, as in [ADR-0008](0008-replace-sessions-rex-carried-over.md),
can close that program as soon as Rex launches it. Running the same resume command in a new
session can also bring up a second copy.

At server startup, keep all matching live sessions when Rex advertises Program Resume or
its capabilities cannot be determined. Rex does not expose whether a program is still queued
to start, so even a session that currently looks like a set of plain shells keeps its session ID.
A block qualifies for individual scrollback recovery only if it is clearly a plain local shell
and the snapshot records that exact block ID with scrollback and no resumable program.
Create a replay shell in a temporary window and swap it into the original layout position.
The new shell prints its saved output
during startup without typing a command. This keeps the session and sibling blocks in place
while giving the replaced shell a fresh ID.

Rex's terminal write method sends input to the foreground process. It cannot append output
to an existing terminal, so it isn't suitable for replay. Program Resume records describe which
program may resume at the next restart. They do not provide a readiness signal for a pending
launch in this instance.

A preserved session counts as handled for autosave and is exempt from app-session cleanup.
On older Rex builds, the whole-session startup behavior in ADR-0008 still applies. Manual
`restore --force` replaces whole sessions, and ordinary `restore` skips matching live sessions.
