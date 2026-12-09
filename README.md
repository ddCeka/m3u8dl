# m3u8dl

Cross-platform downloader for MPD, M3U8, and Microsoft Smooth Streaming manifests, written in Rust.

## Features

- Downloads DASH, HLS, and MSS streams
- Supports single-file and multi-track output
- Interactive or automatic track selection
- Video, audio, and subtitle filters
- HLS AES-128 and CENC/SAMPLE-AES decryption
- Live stream recording limits
- Custom headers, proxy settings, retry counts, and download limits
- MP4, MKV, and TS muxing via FFmpeg
- Configuration files and argument files

## Requirements

- Rust and Cargo
- FFmpeg, unless downloading a single track or using `--skip-merge`
- An mp4decrypt or Shaka Packager binary for CENC/SAMPLE-AES decryption, if required

## Installation

```bash
git clone https://github.com/ddCeka/m3u8dl.git
cd m3u8dl
cargo build --release
```

The executable will be available at:

```text
target/release/m3u8dl
```

## Basic usage

```bash
m3u8dl "<manifest-url>"
```

Example:

```bash
m3u8dl "https://example.com/manifest.m3u8" \
  --save-dir ./downloads \
  --save-name video
```

After reading the manifest, the tool displays available tracks and can prompt for track selection.

Enter a selection such as:

```text
0 8
```

Or enter `all` to select every track.

## Command-line options

| Option | Description | Default |
|---|---|---|
| `<INPUT>` | Stream URL or local manifest file path | Required |
| `--save-dir <DIR>` | Output directory | `.` |
| `--save-name <NAME>` | Output filename without extension | Inferred |
| `--tmp-dir <DIR>` | Temporary segment directory | `. <output>_tmp` |
| `--base-url <URL>` | Override base URL for relative manifest paths | — |
| `--thread-count <COUNT>` | Concurrent download threads | `16` |
| `--download-retry-count <COUNT>` | HTTP retries per segment | `3` |
| `--http-request-timeout <SECONDS>` | HTTP request timeout | `30` |
| `-R, --max-speed <LIMIT>` | Download speed limit, such as `10M` or `500K` | — |
| `-H, --header <HEADER>` | HTTP header, such as `"User-Agent: ..."`. Repeatable | — |
| `--custom-proxy <URL>` | HTTP or SOCKS proxy URL | — |
| `--no-system-proxy` | Disable system proxy detection | `false` |
| `--auto-select` | Automatically select best video, audio, and subtitle tracks | `false` |
| `-v, --select-video <FILTER>` | Video filter | — |
| `-a, --select-audio <FILTER>` | Audio filter | — |
| `-s, --select-subtitle <FILTER>` | Subtitle filter | — |
| `--drop-subtitle` | Exclude subtitle tracks | `false` |
| `--ad-keyword <KEYWORD>` | Exclude HLS segments containing this URL keyword. Repeatable | — |
| `--key <KEY>` | Decryption key in `KID:KEY` or `KEY` hex format. Repeatable | — |
| `--custom-hls-method <METHOD>` | Override HLS method: `AES-128`, `AES-128-ECB`, or `NONE` | — |
| `--custom-hls-key <HEX>` | Override the HLS decryption key | — |
| `--custom-hls-iv <HEX>` | Override the HLS initialization vector | — |
| `--decryption-engine <ENGINE>` | External engine: `mp4decrypt`, `shaka-packager`, or `ffmpeg` | `mp4decrypt` |
| `--decryption-binary-path <PATH>` | Custom decryption binary | — |
| `--ffmpeg-binary-path <PATH>` | Custom FFmpeg binary | — |
| `--skip-merge` | Keep downloaded tracks separately | `false` |
| `--skip-merge-error` | Skip segment download errors | `false` |
| `--del-after-done` | Remove temporary segment files after completion | `true` |
| `-M, --mux-format <FORMAT>` | Mux format: `mp4`, `mkv`, or `ts` | `mp4` |
| `--live-record-limit <LIMIT>` | Live recording limit, such as `01:30:00`, `PT1H30M`, or seconds | — |

## Track filters

Track filters accept:

- `best`
- `worst`
- `all`
- A regular expression matching resolution, language, name, or codec

Examples:

```bash
m3u8dl manifest.mpd --select-video "best" --select-audio "eng"

m3u8dl manifest.m3u8 --select-video "2160|1080" --select-audio "all"

m3u8dl manifest.m3u8 --auto-select --drop-subtitle
```

## Custom headers and proxy

```bash
m3u8dl "https://example.com/video.m3u8" \
  -H "User-Agent: Mozilla/5.0" \
  -H "Referer: https://example.com/" \
  --custom-proxy "http://127.0.0.1:7890"
```

To use a SOCKS proxy:

```bash
m3u8dl "https://example.com/video.m3u8" \
  --custom-proxy "socks5://127.0.0.1:1080"
```

## HLS decryption overrides

```bash
m3u8dl "https://example.com/video.m3u8" \
  --custom-hls-method AES-128 \
  --custom-hls-key 0123456789abcdef0123456789abcdef \
  --custom-hls-iv 00000000000000000000000000000000
```

## CENC or SAMPLE-AES decryption

Use hexadecimal keys, or associate them with a key ID:

```bash
m3u8dl "https://example.com/video.mpd" \
  --key "0123456789abcdef0123456789abcdef" \
  --decryption-engine mp4decrypt
```

For an explicitly associated key:

```bash
m3u8dl "https://example.com/video.mpd" \
  --key "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567:0123456789abcdef0123456789abcdef"
```

## Live recording

```bash
m3u8dl "https://example.com/live.m3u8" \
  --live-record-limit "01:30:00" \
  --save-name live-recording
```

Supported limits include HH:MM:SS, MM:SS, ISO 8601 duration, or a number of seconds.

## Argument files

Pass arguments from a file:

```bash
m3u8dl @download-options.txt
```

Arguments are split using shell-style parsing.

At startup, the tool also automatically loads `m3u8dl.conf` located next to the executable:

```text
--save-dir ./downloads
--thread-count 8
--download-retry-count 5
```

## Logging

Set the log level through `RUST_LOG`:

```bash
RUST_LOG=debug m3u8dl "https://example.com/video.m3u8"
```

Supported values include `error`, `warn`, `info`, `debug`, and `trace`. The default is `info`.

## Development

Run tests:

```bash
cargo test
```

Build in debug mode:

```bash
cargo build
```

Build an optimized release:

```bash
cargo build --release
```

Test urls

- [Example](example-url.md)

## License

[MIT License](LICENSE).
