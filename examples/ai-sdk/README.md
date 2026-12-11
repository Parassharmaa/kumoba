# Vercel AI SDK example

Gives a Vercel AI SDK agent `run_code`, `write_file`, `read_file` and desktop `computer` tools that run inside a kumoba Linux VM sandbox instead of on your host.

## Requirements

- Node 22.18 or later
- A running `kumobad` with the `default` image ([getting started](https://kumoba.dev/getting-started))
- An `OPENAI_API_KEY`

## Run

```sh
npm install
OPENAI_API_KEY=... npm start
```

To run the desktop computer-use example (`computer.ts`), which opens Chromium in the sandbox and prints a watch-only live view URL:

```sh
OPENAI_API_KEY=... npm run computer
```

See the [Vercel AI SDK section of the agent frameworks guide](https://kumoba.dev/guide/agent-frameworks#vercel-ai-sdk) for details.
