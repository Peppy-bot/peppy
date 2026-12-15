# Starlight Starter Kit: Basics

[![Built with Starlight](https://astro.badg.es/v2/built-with-starlight/tiny.svg)](https://starlight.astro.build)

```
npm create astro@latest -- --template starlight
```

> 🧑‍🚀 **Seasoned astronaut?** Delete this file. Have fun!

## 🚀 Project Structure

Inside of your Astro + Starlight project, you'll see the following folders and files:

```
.
├── public/
├── src/
│   ├── assets/
│   ├── content/
│   │   └── docs/
│   └── content.config.ts
├── astro.config.mjs
├── package.json
└── tsconfig.json
```

Starlight looks for `.md` or `.mdx` files in the `src/content/docs/` directory. Each file is exposed as a route based on its file name.

Images can be added to `src/assets/` and embedded in Markdown with a relative link.

Static assets, like favicons, can be placed in the `public/` directory.

## 🧞 Commands

All commands are run from the root of the project, from a terminal:

| Command                                       | Action                                           |
| :---------------------------------------------| :----------------------------------------------- |
| `npm install`                                 | Installs dependencies                            |
| `npm run dev`                                 | Starts local dev server at `localhost:4321`      |
| `npx astro dev --host 0.0.0.0 --port 4321`    | Starts dev server on LAN                         |
| `npm run build`                               | Build your production site to `./dist/`          |
| `npm run preview`                             | Preview your build locally, before deploying     |
| `npm run check`                               | Type-checks the site and its components          |
| `npm test`                                    | Runs the unit tests of `src/lib`                 |
| `npm run test:browser`                        | Runs the browser tests of `tests/browser` against the build (run `npm run build` and `npx playwright install` first) |
| `npm run astro ...`                           | Run CLI commands like `astro add`, `astro check` |
| `npm run astro -- --help`                     | Get help using the Astro CLI                     |

## Visual baselines

The `docs-site` job compares screenshots in Chromium on Linux. If a comparison
fails, download the `docs-site-playwright` artifact from the Tests run. Open
`playwright-report/index.html` and review the expected, actual and diff images
in `test-results/` before accepting a visual change.

To record an intentional change, run this command from `docs/` with Docker.
It uses the same Node 26, browsers and fonts as CI and keeps the container's
dependencies separate from your local `node_modules`.

```sh
docker run --rm --platform linux/amd64 --shm-size=1g \
  --user "$(id -u):$(id -g)" -e HOME=/tmp -e CI=true \
  -v "$PWD:/docs" -w /docs --tmpfs /docs/node_modules:exec,mode=1777 \
  mcr.microsoft.com/playwright:v1.66.0-noble@sha256:34fd38488e4367bb217f88795119f8f07eb2822ee8684d7f24d3430945319bbe \
  sh -ec 'npm ci && npm run build && npm run test:browser -- --project=chromium --update-snapshots=all visual'
```

Review the changes under `tests/browser/visual.spec.ts-snapshots/` and commit
only the intended screenshots. To check the baselines, omit
`--update-snapshots=all`. When upgrading `@playwright/test` in
`package-lock.json`, use the matching image tag and digest here and in
`../.github/workflows/tests.yml`.

## 👀 Want to learn more?

Check out [Starlight’s docs](https://starlight.astro.build/), read [the Astro documentation](https://docs.astro.build), or jump into the [Astro Discord server](https://astro.build/chat).

