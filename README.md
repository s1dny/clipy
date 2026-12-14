<h1 align="center">Clipy</h1>

<p align="center">Turns a speaker's long videos into a YouTube clip channel.</p>

Give Clipy a channel and a speaker. Once a day, a Claude Code agent finds that person's talks,
podcasts and streams, picks excerpts that stand on their own, and schedules them as uploads of
8 to 20 minutes. The agent decides the sources, cuts, titles, descriptions and thumbnails.
Clipy downloads, transcribes, renders, uploads and keeps the records.

## Run

```sh
cp config.toml.example config.toml   # add a [channels.<name>] table
cp .env.example .env                 # fill in the keys
cargo install --path .
clipy auth <name>                    # sign the channel in to YouTube
clipy serve                          # MCP server and background jobs
clipy agent <name>                   # one daily run
```

Clipy runs `ffmpeg`, `ffprobe`, `yt-dlp` and `claude` from PATH. Enable the YouTube Data,
Analytics and Reporting APIs in Google Cloud and save a Desktop OAuth client as
`client_secrets.json`; set the app to "In production" so tokens last longer than a week.

To clip one video by hand:

```sh
clipy prepare <url>                                 # download and transcribe
clipy transcript <url>                              # read the transcript
clipy process <name> <url> --clips selections.json  # render the clips
```

## How a clip gets to YouTube

1. **Serve.** `clipy serve` is an MCP server with one endpoint per channel, `/mcp/<channel>`.
   Its tools search YouTube, read transcripts, render and upload clips and call the Google APIs.
   Downloads, renders and uploads run as [jobs](src/jobs.rs) that survive a restart.
2. **Pick.** `clipy agent` runs `claude -p` once per channel against that endpoint, with
   [`agent/prompt.md`](agent/prompt.md) followed by the channel's `policy` from `config.toml`.
   The agent keeps notes from one run to the next.
3. **Render and publish.** The [pipeline](src/pipeline.rs) renders the agent's source ranges
   in [one ffmpeg encode](src/render.rs) and queues the upload. A
   [thumbnail](src/thumbnails.rs) pairs the speaker with an illustration of the clip's idea.
4. **Report.** When every channel has finished, a second agent sends a short report to Matrix.
   `clipy studio` reads YouTube Studio analytics through a signed-in Chromium and sends the
   requests the public API doesn't offer, such as turning on ads.

## Build and test

```sh
cargo fmt
cargo clippy --all-targets
cargo test --release
nix build
```

The tests run the real binary against ffmpeg, SQLite and Chromium, with Google, Studio and
OpenRouter replaced by local servers behind a TLS proxy. Set `CLIPY_TEST_CHROME` if Chromium
isn't found. The flake's NixOS module ([`nix/module.nix`](nix/module.nix)) runs the server, the
agent at 04:00 daily and, when `studioCdp` is set, the Studio collector.
