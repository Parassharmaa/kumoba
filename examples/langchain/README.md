# LangChain.js example

Gives a LangChain.js agent `run_code`, `write_file` and `read_file` tools that execute inside a kumoba Linux VM sandbox instead of on your host.

## Requirements

- Node 22.18 or later
- A running `kumobad` with the `default` image ([getting started](https://kumoba.dev/getting-started))
- An `OPENAI_API_KEY`

## Run

```sh
npm install
OPENAI_API_KEY=... npm start
```

See the [LangChain.js section of the agent frameworks guide](https://kumoba.dev/guide/agent-frameworks#langchainjs) for details.
