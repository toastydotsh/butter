# Record Claude Code sessions in butter

Add these hooks to ~/.claude/settings.json, merging them with any hooks you
already have. They run `butter hook claude-code`, which records prompts,
tool calls (not their output), replies, and file edits in the timeline of the
change you're working on. It does nothing outside butter repositories.
