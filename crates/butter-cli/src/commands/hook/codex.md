# Record Codex sessions in butter

Add these hooks to ~/.codex/hooks.json, merging them with any hooks you
already have, then trust them with /hooks in Codex. They run
`butter hook codex`, which records prompts, tool calls (not their output),
replies, and file edits in the timeline of the change you're working on. It
does nothing outside butter repositories.
