# Vendored SingleFile CLI

## Upstream source

- [JoeyTeng/single-file-cli](https://github.com/JoeyTeng/single-file-cli)
- Version `2.31.0` at commit `91d85dbaa7a6c75823a81fd07249b5f10f3d15a0`
- AGPL-3.0-or-later. The upstream `LICENSE` and source are included here.

The CLI sources and assets are copied from that exact commit. The copy excludes upstream test fixtures and CI workflows. The local `build.sh` compiles the CLI with the locked JSR runtime dependencies in `vendor/`.

## Local security patches

Four small changes are applied to the pinned source:

- `lib/chromium.js` escapes Windows switch values in one pass, preserving quoting for embedded quotes and trailing backslashes without the upstream backtracking regex.
- `single-file-cli-api.js` strips URL fragments with `indexOf` and `slice` instead of the upstream lazy regex.
- `lib/cdp-client-util.js` rejects non-HTTP(S) URLs before proxied fetch handling can reach the local-file compatibility path. Unproxied fetch behavior remains as upstream.
- `lib/cdp-client.js` matches document responses using fragment-free URL comparisons while retaining the original URLs for redirects and navigation.

These patches are part of the corresponding source for the locally built executable; all other retained upstream files remain from the pinned commit.

## Vendored runtime dependencies

The upstream `deno.lock` pins this runtime graph:

| Module | Resolved version | Integrity from `deno.lock` | License |
| --- | --- | --- | --- |
| `jsr:@simple-cdp/simple-cdp` | `1.10.2` | `e66d052b3fa196562001a3b3c0f7cb9c184973a333b14620aa6e76c626c14a91` | MIT |
| `jsr:@std/path` | `1.1.6` | `c68485c2a4dfbb5ae3cc74fae4e8c4e5d874cf8a8ed12927917235c758b46cbe` | MIT |
| `jsr:@std/internal` | `1.0.14` | `291516b3d4c35024d6ffbc0a9df5bf4c64116e05b50012cf846710152d2ffdf7` | MIT |

Their source files and JSR metadata are under `vendor/jsr.io/`; the corresponding license texts are kept with each package. The license file hashes match the per-file checksums in the pinned JSR metadata. No npm runtime packages are used. The npm packages in the upstream lock are development tooling and are not part of the compiled entrypoint.

## Build

Use the pinned Deno `2.9.8` toolchain. For example, on Apple Silicon, the official `deno-aarch64-apple-darwin.zip` release archive has SHA-256 `9f0bf660393da2eaff044cdc7444cb08c73f235849b61d224d825a194ce7c98e`. The build helper verifies the tool version before compiling:

```sh
DENO_BIN=/path/to/deno-2.9.8 ./vendor/single-file-cli/build.sh [output-path]
```

The default output is `vendor/single-file-cli/dist/single-file`. Relative output paths resolve against the caller's current directory. The helper compiles for the host architecture with the committed JSR vendor tree and `--vendor --cached-only --frozen`. The standalone executable contains the Deno runtime and SingleFile dependency graph.

For Apple Silicon, a cold Deno compile also needs the compiler's `denort-aarch64-apple-darwin.zip` seed from Deno `2.9.8`. The official `dl.deno.land` artifact has SHA-256 `451539e096b086ebf14b658ca79b2f8476f466698196d36ad7f1fd0b0d39a1ce`. Place the seed in `DENO_DIR/dl/release/v2.9.8/` to prepare the toolchain for offline builds.

The helper uses `--no-check` because Deno's checker otherwise asks for `npm:@types/node` from the upstream package/type context. The compiled JavaScript entrypoint resolves three JSR runtime modules and zero npm modules.

The build grants `--allow-read`, `--allow-write`, `--allow-env`, `--allow-run`, and `--allow-net` for the CLI and browser launch. Deno checks permissions against the ultimate URL even when an HTTP proxy is configured, so the archive wrapper supplies the public-only proxy via `--http-proxy-server` on every capture.

## CLI and browser behavior

Use the positional output filename:

```sh
single-file <url> <output-file> \
  --browser-executable-path=<chrome-wrapper> \
  --browser-arg=--mute-audio \
  --http-proxy-server=http://127.0.0.1:<port>
```

Use an existing directory when setting `--output-directory`. The CLI writes the page to the positional output file and logs capture status to stderr. Passing `--browser-arg=--mute-audio` explicitly supplies the required Chrome mute flag.

On macOS, the upstream CLI launches Chromium with its sandbox first, then retries with `--no-sandbox` if Chromium exits during startup. The feature wrapper rejects that fallback. On Linux, upstream defaults to `--no-sandbox`.

## Verification record

Built on Apple Silicon macOS with Deno `2.9.8` using `--vendor --cached-only --frozen --no-check`. The cold compile succeeded with a fresh `DENO_DIR` seeded only with the pinned `denort` archive. The executable reported `2.31.0` for `--version`.
