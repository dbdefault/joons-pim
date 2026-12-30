# joons-pim

Lightweight Rust MCP module for Personal Information Management (Notion, Google Keep, Google Tasks, and Google Calendar) in JOONS 3.0.

## Features

- Notion tools: `notion.search`, `notion.read`, `notion.create`, `notion.append`, `notion.update`
- Google Keep tools: `keep.list`, `keep.search`, `keep.create`, `keep.append`, `keep.update`
- Google Tasks & Calendar tools: `tasks.lists`, `tasks.list`, `tasks.search`, `tasks.create`, `tasks.complete`, `calendar.list`
- Provider filtering via `--only notion` or `--only google`

## Build & Test

```bash
cargo test --locked
cargo build --release --locked
```

## Configuration

Configure upstream CLI binaries and credentials via environment variables as documented in `src/`.

## License

MIT
