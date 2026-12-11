# Claude Agent SDK example

Exposes kumoba `run_code`, `write_file`, `read_file` and `screenshot` tools to the Claude Agent SDK through an in-process MCP server so code runs inside a kumoba Linux VM sandbox instead of on your host.

## Requirements

- Node 22.18 or later
- A running `kumobad` with the `default` image ([getting started](https://kumoba.dev/getting-started))
- An `ANTHROPIC_API_KEY`

## Run

```sh
npm install
ANTHROPIC_API_KEY=... npm start
```

See the [Claude Agent SDK section of the agent frameworks guide](https://kumoba.dev/guide/agent-frameworks#claude-agent-sdk) for details.
