# mrm - Manhwa Reader Manager

[![CI](https://github.com/Lucasldab/mrm/actions/workflows/ci.yml/badge.svg)](https://github.com/Lucasldab/mrm/actions/workflows/ci.yml)

A terminal manhwa/manga reader and library manager in Rust. It tracks reading progress, sets each series' status from how you read it, checks sources for new chapters and notifies you when they drop. One PostgreSQL library is shared by every machine you read on.

## Highlights

- **One library, several machines, one notification per chapter.** Laptops and a home server share a Postgres database. New chapters are claimed for notification in a single row-locked `UPDATE`, so a chapter is announced once even when several pollers find it at the same time. The claim comes before the push, so delivery is at-most-once by design.
- **Upgrades never break the machines you have not updated yet.** Migrations only add tables, columns and indexes, and older binaries ignore migrations they do not know, so a laptop on last month's build keeps working after the server migrates.
- **A Cloudflare-fronted source without a headless browser.** Cloudflare rejects clients whose TLS handshake does not look like a browser's. mrm uses [rquest](https://crates.io/crates/rquest), which reproduces Chrome's TLS and HTTP/2 fingerprint in-process. This replaced an earlier Python `curl_cffi` subprocess.
- **A small API for a phone app.** `mrm --serve` serves the library to [mrm-phone](https://github.com/Lucasldab/mrm-phone), with bearer-token auth. Ids in request paths are parsed as integers only and cache paths are built from those integers, so no request can name a file on disk.
- **Nearly 200 tests, including the database code.** CI checks formatting, runs clippy with warnings as errors, and runs the tests against a throwaway Postgres cluster it starts itself.

## Features

- **TUI library** with grid/list views and cover image thumbnails
- **Chapter reader** via external image viewer — supports [imv](https://sr.ht/~exec64/imv/) or [rv](https://github.com/Lucasldab/readingViewer), selectable in `config.toml`
- **Auto-status tracking** — status updates automatically based on your reading progress
- **Background polling** — checks sources for new chapters about 10 s after launch, then on a configurable interval
- **Desktop notifications** via notify-send (mako)
- **Search and add** new series from supported sources
- **Configurable keybinds and theme colors** via TOML

### Supported Sources

- [MangaDex](https://mangadex.org) (REST API)
- [MangaCK](https://mangack.com) (HTML scraping)
- [AsuraScans](https://asurascans.com) (HTML scraping behind Cloudflare, see above; skips early-access/paywalled chapters until they unlock)

## Requirements

- Rust 1.88 or newer (CI builds on current stable)
- PostgreSQL 14+ (see [Database](#database))
- cmake and clang (see [Build dependencies](#build-dependencies))
- Linux with a terminal that supports images (kitty, iTerm2, etc.)
- An image viewer — either [imv](https://sr.ht/~exec64/imv/) or [rv](https://github.com/Lucasldab/readingViewer) (with `rv-msg`) on `PATH`
- notify-send (optional, for desktop notifications)

Asura/Cloudflare-fronted sources work out of the box — no Python or venv needed. TLS impersonation is handled in-process by [rquest](https://crates.io/crates/rquest).

## Installation

```sh
git clone https://github.com/Lucasldab/mrm.git
cd mrm
make build
```

The binary will be at `crates/mrm/target/release/mrm`.

### Build dependencies

Rust, cmake and clang. The Asura scraper uses BoringSSL (via `boring-sys2`), which builds from source and needs cmake plus libclang. Database access uses sqlx with rustls, so OpenSSL is not needed.

- Arch: `pacman -S cmake clang`
- Debian/Ubuntu: `apt install cmake clang libclang-dev`

## Configuration

Create `~/.config/mrm/config.toml`:

```toml
# Chapter reader: "imv" (default) or "rv"
viewer = "rv"

[sources.mangadex]
base_url = "https://api.mangadex.org"
enabled = true

[sources.mangack]
base_url = "https://mangack.com"
enabled = true

[sources.asura]
base_url = "https://asurascans.com"
enabled = true

[notifications]
enabled = true
poll_interval_minutes = 30

[db]
url_file = "~/.config/mrm/db_url"
```

## Database

mrm stores its library in PostgreSQL 14+ (SQLite support was dropped). Create a role and database, e.g.:

```sh
sudo -u postgres psql -c "CREATE ROLE mrm LOGIN PASSWORD 'PASSWORD'"
sudo -u postgres createdb -O mrm mrm
```

Put the connection URL in a file and point `[db] url_file` at it. The file must be `chmod 600` (mrm refuses to start otherwise); `~/` is expanded and relative paths are resolved against the config directory:

```sh
echo 'postgres://mrm:PASSWORD@db-host:5432/mrm' > ~/.config/mrm/db_url
chmod 600 ~/.config/mrm/db_url
```

`MRM_DATABASE_URL` overrides `url_file` when set. Migrations run automatically on startup.

### One daemon per library

Several machines can share one database, but only the host that sends notifications should run `mrm --daemon`. Laptops run the TUI, whose background poller is quiet: it refreshes chapters but never claims notifications.

### Migrations are additive only

Migrations only add tables, columns and indexes. Older binaries ignore migrations they do not know (`set_ignore_missing`), so a machine that has not been updated keeps working after another one migrated the database. Never drop or rename columns or tables; relaxing a constraint is fine.

### Tests

```sh
make test
```

Database tests run against a throwaway Postgres cluster started by `scripts/with-test-pg` (needs `initdb` and `pg_ctl` on `PATH`: Arch `postgresql`; Debian `postgresql` plus `/usr/lib/postgresql/<ver>/bin` on `PATH`). Without `MRM_TEST_DATABASE_URL` the database tests skip.

## Usage

```sh
# Launch the TUI (default)
mrm

# Run as a background polling daemon
mrm --daemon

# Poll once and exit
mrm --once

# Serve the JSON API for mrm-phone (MRM_SERVE_ADDR, default 127.0.0.1:8102;
# token in ~/.config/mrm/serve_token, which must not be group/world-readable)
mrm --serve

# Add series in bulk: one `title<TAB>last chapter read` per line
mrm --import list.tsv --dry-run   # show matches, write nothing
mrm --import list.tsv

# One story on two sites: list likely duplicates, then merge one into the other
mrm --merge
mrm --merge KEEP_ID FROM_ID
```

`--import` searches Asura, then MangaCK, then MangaDex, and adds only exact title
matches (case and punctuation ignored); anything else is listed for you to add by
hand. Chapters up to the given number are marked read, and nothing is pushed to ntfy.

`--merge KEEP FROM` turns FROM's site into a second source of KEEP and deletes
FROM. Chapters are matched by number: a read mark on either copy survives, and
from then on each chapter number is stored once, from whichever site posts it
first, so you get one notification per chapter. KEEP's title, cover and status
stay. Two series from the same site cannot be merged. mrm-phone can do the same
from a series' menu.

## Default Keybinds

| Key | Action |
|-----|--------|
| `j`/`k` | Navigate down/up |
| `h`/`l` | Navigate left/right |
| `gg`/`G` | Jump to top/bottom |
| `Enter` | Open selected |
| `Esc` | Go back |
| `/` | Search library |
| `a` | Add new series |
| `d` | Delete series |
| `s` | Set status |
| `u` | Mark chapter unread |
| `c` | Clear status override |
| `]`/`[` | Next/previous chapter |
| `o` | Sort library |
| `p` | Poll sources for new chapters now (library) |
| `R` | Refresh series from its source: metadata and new chapters (detail) |
| `q` | Quit |

All keybinds can be customized in `config.toml` under `[keys]`.

## Optional: Phone Push Notifications (ntfy)

Off by default — desktop notifications via `notify-send` are the only thing the standard install enables. To also push release alerts to your phone, opt in at build time and configure an [ntfy](https://ntfy.sh) topic.

```sh
make build-daemon
```

Run your own ntfy server if you can, and pick a hard-to-guess topic name (treat it as a shared secret on a public server), install the [ntfy app](https://ntfy.sh/), and subscribe to that same topic. Then add to `~/.config/mrm/config.toml`:

```toml
[notifications.ntfy]
enabled  = true
server   = "https://ntfy.example"     # your self-hosted instance (or https://ntfy.sh)
topic    = "mrm-pick-something-random"
priority = "default"                  # optional: min|low|default|high|max
# auth_token = "tk_..."               # optional, self-hosted with auth only
```

### Notification model

Only non-quiet pollers (`mrm --daemon`, `mrm --once`) on a build that can push claim and notify; the TUI's poller never does. New chapters are claimed in the database (`chapter.notified_at`) in one UPDATE, so each chapter is announced exactly once even with several machines. Chapters that arrive together with a newly added series are never announced, and chapters you have already read are claimed silently. The claim happens before the push, so a failed push is not retried (at-most-once delivery).

Only the host built with `make build-daemon` and an enabled `[notifications.ntfy]` block claims new chapters and pushes them to your phone (plus a desktop pop-up there). Builds without the `ntfy` feature never claim: they log that they are leaving the chapters for the notifying host, so the same `config.toml` works on machines that opt out.

## Theme

Colors are configurable under `[theme]` in `config.toml`. Supports named colors, hex (`#RRGGBB`), and 256-color indices.

```toml
[theme]
accent = "yellow"
status_reading = "#00ff88"
highlight_bg = "236"
```

## imv Viewer

The image viewer (imv) options and keybinds are customizable under `[imv]` in `config.toml`. Both subsections are optional — anything you don't specify keeps the default.

### Options

```toml
[imv.options]
initial_pan = "50 0"      # horizontal center, top of page
scaling_mode = "none"      # 1:1 pixels (alternatives: "shrink", "full", "crop")
pan_limits = "yes"         # prevent panning past image edges
```

### Keybinds

```toml
[imv.binds]
q = "quit"
"<Left>" = "prev; pan 0 0"
"<Right>" = "next; pan 0 0"
j = "pan 0 -50"
k = "pan 0 50"
"<Shift+J>" = "pan 0 -500"
"<Shift+K>" = "pan 0 500"
h = "pan 50 0"
l = "pan -50 0"
"<Up>" = "zoom 1"
"<Down>" = "zoom -1"
f = "fullscreen"
"<scroll-up>" = "pan 0 50"
"<scroll-down>" = "pan 0 -50"
"<shift-scroll-up>" = "pan 0 500"
"<shift-scroll-down>" = "pan 0 -500"
```

To customize, just override the keys you want. For example, to increase pan speed and add a reset-zoom bind:

```toml
[imv.binds]
j = "pan 0 -100"
k = "pan 0 100"
r = "scaling_mode none"
```

> **Note:** If you provide `[imv.binds]`, it **replaces** all default binds, so include every bind you want.

See the [imv man page](https://man.sr.ht/~exec64/imv/) for all available options and commands.

## rv Viewer

[`rv`](https://github.com/Lucasldab/readingViewer) is an alternative reader that streams pages into a vertical continuous-scroll view, which suits webtoon-style content better than imv's paged mode. Select it by setting `viewer = "rv"` at the top of `config.toml`. When a chapter opens, mrm launches `rv`, reads the socket path it prints on stdout, and pushes new pages to it via `rv-msg` as they finish downloading — so you can start reading before the whole chapter is ready.

### Options

```toml
[rv]
scroll_speed      = 80    # pixels per scroll tick
fast_scroll_speed = 600   # pixels per fast-scroll tick
fullscreen        = true
```

### Keybinds

Defaults roughly follow vim motion:

```toml
[rv.binds]
q       = "quit"
j       = "scroll_down"
k       = "scroll_up"
J       = "fast_scroll_down"
K       = "fast_scroll_up"
space   = "page_down"
g       = "top"
G       = "bottom"
up      = "zoom_in"
down    = "zoom_out"
equals  = "zoom_reset"
f       = "fullscreen"
h       = "pan_left"
l       = "pan_right"
```

As with imv, providing `[rv.binds]` **replaces** the default set, so include every bind you want.

Requires the `rv` and `rv-msg` binaries to be on your `PATH`.

## Disclaimer

This project does not host, store, or distribute any copyrighted content. It simply interacts with publicly available third-party websites and APIs. The developers are not responsible for any misuse of this software or for any content accessed through it.

This software is provided for **personal and educational purposes only**. Users are solely responsible for ensuring their use complies with applicable laws and the terms of service of any third-party sources. The developers do not condone or encourage piracy in any form.

If you are a copyright holder and believe this project infringes on your rights, please open an issue on this repository.

## License

MIT - see [LICENSE](LICENSE)
