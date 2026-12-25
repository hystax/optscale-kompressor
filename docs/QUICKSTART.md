# QUICKSTART

Every way to run OptScale Kompressor, shortest first. All output below is real — copied
from a run, not written from memory.

```bash
make release
./target/release/kompressor version
```

(`cargo build --release -p kompressor-cli` does the same thing; `make` on its own
lists the rest.)

Everything after this assumes `kompressor` is on your `PATH`.

To leave compression on for every agent on the machine rather than one session,
`kompressor setup` configures the service and Claude Code, Codex and opencode
in one go, and `kompressor setup remove` undoes it: [SETUP.md](SETUP.md).

---

## 1. Wrap an agent

The short path. Nothing to configure, nothing to clean up.

```bash
kompressor wrap claude
```

That picks a port, starts the proxy with an Anthropic upstream mounted, waits
for it to answer, sets `ANTHROPIC_BASE_URL` for the agent, runs `claude` in the
foreground, and stops the proxy when you quit. Your own arguments go after `--`:

```bash
kompressor wrap claude -- --model opus
kompressor wrap aider -- --model sonnet
```

**What `wrap` does and does not promise.** For most agents it puts the base-URL
variable the agent documents into that agent's environment. Whether the agent
*reads* that variable for the provider you are using is the agent's business,
and the entries below differ:

- **codex** ignores `OPENAI_BASE_URL` entirely (measured on 0.155.1). Under a
  ChatGPT login it is pointed at the proxy with `-c openai_base_url` on its
  command line, which leaves its config alone (see [`CODEX.md`](CODEX.md) for
  why). Under an API key it is wrapped by editing `$CODEX_HOME/config.toml`:
  marker-delimited blocks, with a custom provider, added at startup and
  removed on exit, everything outside them preserved byte for byte. `wrap`
  reads the login mode from codex's own `auth.json`; `kompressor unwrap codex`
  removes a block left behind by a session that was killed.
- **opencode** (2.x) must not get the variable at all: `OPENAI_BASE_URL` in its
  environment makes every OpenAI model "unavailable" (measured on 2.2.4). It is
  wrapped through its configuration instead — `OPENCODE_CONFIG_CONTENT` plus
  `--standalone` for a launched session, the global `opencode.json` and an
  `opencode reload` for `--attach`, which is how OpenCode Desktop is reached.
  [OPENCODE.md](OPENCODE.md) has the details.
- **claude** reads it and routes correctly. It pins its whole prompt with a
  `cache_control` breakpoint, so compression needs
  `proxy.providers.anthropic.frozen_prefix = "first_seen"`, which the packaged
  configuration sets along with the rest of the Anthropic profile.
  [CLAUDE-CODE.md](CLAUDE-CODE.md) lists the settings and how to check them.

You do not have to remember any of this: `wrap` counts what reached the proxy
and tells you on the way out, which is how each of the above was found.

Which agents are known:

```console
$ kompressor wrap --list
Agents kompressor wrap knows:
  cursor-agent  Cursor Agent CLI — cannot be compressed (see below)
  cursor        Cursor (GUI editor; base URL set by hand in Settings)
  claude        Claude Code (Anthropic Messages)
  codex         OpenAI Codex CLI (OpenAI Responses), via a -c flag or its config file
  opencode      opencode CLI/TUI and Desktop (openai, anthropic, OpenCode Zen and Go), via its config
  aider         aider (OpenAI Chat or Anthropic Messages, by model)

Anything else: kompressor wrap --env NAME=root|v1 -- <command> [args]
`root` for a base URL the client appends /v1/… to, `v1` for one that already ends in /v1.
```

### Anything not in that list

Name the variable your tool reads and the URL shape it wants. `root` is for a
client that appends `/v1/messages` itself; `v1` is for one that expects a URL
already ending in `/v1`:

```bash
kompressor wrap --env OPENAI_BASE_URL=v1 -- my-agent --flag
kompressor wrap --env LLM_BASE_URL=v1 --env ANTHROPIC_BASE_URL=root -- some-tool
```

To put the variables into your *current* shell instead of launching anything:

```console
$ kompressor wrap claude --print
export ANTHROPIC_BASE_URL=http://127.0.0.1:8817
```

```bash
eval "$(kompressor wrap claude --print)"   # needs a proxy already running
```

### Useful flags

| Flag | What it does |
|---|---|
| `--mode aggressive` | compress harder for this session; nothing is retained (§4) |
| `--port 9000` | pin the port instead of taking the configured one |
| `--config ./kompressor.toml` | run the proxy under a specific configuration |
| `--no-proxy` | require one to be running already; fail rather than start one |
| `--attach` | configure an agent this command does not launch (below) |

### Two terminals

Run `kompressor wrap` in as many terminals as you like. The first starts a
proxy; the rest find it and use it. Whoever leaves last turns it off:

```console
# terminal 1
$ kompressor wrap claude
kompressor: proxy on 127.0.0.1:8817 (mode recoverable), log ~/.kompressor/logs/proxy-8817.log

# terminal 2
$ kompressor wrap codex
kompressor: using the proxy already listening on 127.0.0.1:8817
```

Quitting terminal 2 leaves the proxy up for terminal 1. Quitting terminal 1 then
stops it. A session that is killed outright leaves a marker behind; the next
session sweeps it, because a marker is believed only while its owner is alive.

### Editor-hosted agents: `--attach`

Environment variables only reach a process this command starts. An agent
launched by your editor never sees them, so for those the base URL goes into the
settings file the agent reads:

```console
$ kompressor wrap claude --attach
kompressor: proxy on 127.0.0.1:8817 (mode recoverable), log ~/.kompressor/logs/proxy-8817.log
kompressor: /your/project/.claude/settings.local.json ANTHROPIC_BASE_URL=http://127.0.0.1:8817
kompressor: attached. Ctrl-C restores the settings and releases the proxy.
```

Ctrl-C puts the file back exactly as it was, including a base URL you had set
yourself. If the session is killed before it can, recover with:

```bash
kompressor unwrap claude
```

---

## 2. The proxy, for any client

`wrap` is a convenience over this. Point any OpenAI- or Anthropic-compatible
client at the listener:

```bash
kompressor serve --proxy --api --config kompressor.toml
export OPENAI_BASE_URL=http://127.0.0.1:8817/v1
```

The proxy needs to know where to forward. The longest matching path prefix wins,
so a catch-all mount cannot hide a more specific provider:

```toml
[[proxy.upstreams]]
name = "anthropic"
path_prefix = "/v1/messages"
base_url = "https://api.anthropic.com"
forward_auth = true                   # the client's own key is passed through
api_family = "anthropic"              # optional; "passthrough" disables parsing

[[proxy.upstreams]]
name = "openai"
path_prefix = "/v1"
base_url = "https://api.openai.com"
forward_auth = true
api_family = "openai"
```

`api_family` defaults to `"auto"`: known endpoints are detected from the
forwarded path. Set `"passthrough"` explicitly for endpoints the proxy should
relay without parsing.

`path_prefix` and `strip_prefix` are flat keys, and unknown keys are refused —
a `match = { … }` table is a parse error, not a silently ignored mount.

Mount several providers under names of your own with `strip_prefix`:

```toml
[[proxy.upstreams]]
name = "local"
path_prefix = "/ollama/"
strip_prefix = true                   # /ollama/v1/chat/… reaches the upstream as /v1/chat/…
base_url = "http://127.0.0.1:11434"
```

In `recoverable` mode the proxy also offers the model a retrieve tool and
**executes it itself**, so a client that has never heard of OptScale Kompressor still
gets elided content back when the model asks for it.

---

## 3. The HTTP API

For a harness that wants to compress explicitly rather than in flight.

```bash
kompressor serve --api --config kompressor.toml
```

```console
$ curl -s localhost:8817/v1/compress -H 'content-type: application/json' -d '{
    "messages": [
      {"role": "user", "content": "what failed?"},
      {"role": "tool", "content": "<300 lines of log>"}
    ]}' | jq .stats
{
  "tokens_in": 8770,
  "tokens_out": 635,
  "ratio": 0.07240593,
  "chars_in": 18991,
  "chars_out": 1377,
  "compressed_messages": 1,
  "skipped_messages": 1,
  "by_type": { "log": 1 },
  "mode": "recoverable",
  "refs_emitted": 1,
  "ref_bytes_emitted": 17639,
  "router_version": "algorithmic-v2-rs"
}
```

The tool turn comes back with the repetition folded and a handle for what left:

```text
2026-09-18 10:00:00 INFO  [worker-0] processed job 0 in 0ms [×280 ref:k_CQGMaWIdTfth]
2026-09-18 10:00:40 INFO  [worker-0] processed job 280 in 280ms
…
```

The user turn is byte-identical: `skipped_messages: 1`.

Ask for the fragment back:

```console
$ curl -s localhost:8817/v1/retrieve -H 'content-type: application/json' \
      -d '{"ref":"k_CQGMaWIdTfth"}' | jq '{found, total_lines, total_chars}'
{ "found": true, "total_lines": 279, "total_chars": 17639 }
```

| Endpoint | Purpose |
|---|---|
| `POST /v1/compress` | a conversation in, a conversation out |
| `POST /v1/compress/raw` | one string in, one string out |
| `POST /v1/retrieve` | a handle in, the elided bytes out |
| `POST /v1/detect` | classify a payload without compressing it |
| `GET /v1/stats/summary` `by_type` `histogram` `requests` `retrievals` `store` | the same reports as `kompressor stats` — mounted only when `stats.enabled` (the default); with statistics off the whole prefix 404s |
| `GET /v1/stats/live` | live statistics: JSON, or a dashboard that refreshes itself when opened in a browser (`?format=html`) |
| `GET /v1/stats/cache` | prompt-cache analysis: reads, writes and lost prefixes per conversation, keep-warm, idle gaps — JSON or a page (`?format=html`) |
| `GET /v1/stats/trends` `yield` `store-health` `keepwarm` `upstream` `engine` | the dashboards: long-horizon trends, yield by content type, ref-store health, keep-warm return, upstream incidents, engine time — JSON or a page (`?format=html`); on the statistics listener at `/trends`, `/yield`, `/store`, `/keepwarm`, `/upstream`, `/engine`, with a conversation timeline at `/timeline` |
| `GET /v1/refs` | the ref browser: the fragments recoverable compression stored, searchable, as JSON or a page — off unless `refs.browse = true` |
| `POST /v1/maintenance/backup` | every database as one `.tar.gz`, from the Maintenance page or `curl` — off unless `maintenance.backup = true`; `kompressor backup` does the same from a shell |
| `GET /healthz` `/readyz` `/metrics` | liveness, readiness, Prometheus |

`/v2` is served as an alias of `/v1` so a client pinned to either keeps working.

### Live statistics on a port of their own

```toml
[server]
stats_listen = "127.0.0.1:8818"
```

Then open `http://127.0.0.1:8818/` for the dashboard, or ask for JSON:

```bash
curl -s 'http://127.0.0.1:8818/v1/stats/live?window=15m&recent=10'
```

`http://127.0.0.1:8818/cache` is the cache analysis (below), and
`/v1/stats/cache` its JSON.

The listener serves only the dashboard, the cache page, the JSON and the probes, and it runs
whatever surfaces `serve` was started with — so a proxy-only service has a
dashboard too. Leave `stats_listen` empty to serve `/v1/stats/live` only on the
API listener. `KOMPRESSOR__SERVER__STATS_LISTEN` sets it from the environment.

### Analysing the prompt cache

`/cache` on the statistics listener, or `/v1/stats/cache` on the API listener,
shows what the provider's prompt cache did with the traffic the proxy relayed:

- how much input was read from cache, written to it (five-minute and one-hour
  entries apart) and sent fresh, and what that cost against no cache at all,
  in input-equivalent tokens so that no price list is needed;
- every turn that failed to read back what the previous turn of its
  conversation left cached, and why: **expiry** when the conversation had idled
  past the cache lifetime (five minutes, or an hour once it wrote one-hour
  entries), a **prefix change** when it had not — something rewrote the bytes;
- the idle gaps before client turns, and how often each length was read back;
- the keep-warm pings: warm, cold, failed, what they cost, and how many pauses
  over five minutes they bridged;
- each conversation, the costliest losses first; click one for its turns.

```bash
curl -s 'http://127.0.0.1:8818/v1/stats/cache?window=24h&conversations=20'
curl -s 'http://127.0.0.1:8818/v1/stats/cache?window=24h&conversation=0123456789abcdef'
```

It reads only counts, like the live view, so it needs no switch beyond
statistics being on, and the same key.

### Browsing the ref store

Recoverable compression keeps what it elided behind a handle. To see what is
there — what the proxy took out of a session, whether a secret ended up in a
fragment — turn the ref browser on:

```toml
[refs]
browse = true
```

Then open `/v1/refs` on the API listener, or `http://127.0.0.1:8818/refs` on
the statistics listener, for a page that lists the fragments newest first, with
search over their text, handles and request ids, filters by kind, and each
fragment in full with every time a model asked for it. JSON is the same path:

```bash
curl -s 'http://127.0.0.1:8080/v1/refs?q=AWS_SECRET&order=largest&limit=20'
curl -s 'http://127.0.0.1:8080/v1/refs/k_AbC123dEf456'
curl -s -X DELETE 'http://127.0.0.1:8080/v1/refs/k_AbC123dEf456'
```

Looking is not using: nothing here restarts a fragment's idle window or counts
as a retrieval. A key sees only its own tenant's fragments. Fragments are tool
output, so the browser is off by default — with it on and `auth.mode = "none"`,
anyone who can reach the listener can read them. `KOMPRESSOR__REFS__BROWSE=true`
sets it from the environment.

### Backing up

Two files hold what cannot be recomputed: `stats.db`, the history every
dashboard is drawn from, and `refs.db`, the content behind every handle. A
backup is a consistent snapshot of both in one `.tar.gz`, taken while the
service runs.

From a shell on the host — nothing to turn on, and the thing to schedule:

```bash
kompressor backup --config /etc/kompressor/config.toml --out /var/backups/kompressor
```

`--out` is a directory to put a timestamped archive in
(`kompressor-backup-20261120-071530.tar.gz`) or a file to create; an existing
file is never replaced. The archive is created readable by its owner alone.

From a browser, turn it on:

```toml
[maintenance]
backup = true
```

and open **Maintenance** — beside *Ref store* on every page, at
`http://127.0.0.1:8818/maintenance` on the statistics listener — then
*Download backup*. Or:

```bash
curl -s -X POST -OJ http://127.0.0.1:8080/v1/maintenance/backup
```

The archive holds every tenant's statistics and every stored fragment, so it is
off by default, and with API keys configured a tenant's key does not unlock it:
send the shared secret (`x-kompressor-secret`). The configuration and the
interception CA are not included — they hold keys.

To have the service take them itself, give it a directory:

```toml
[maintenance]
backup_dir = "/var/lib/kompressor/backups"
backup_every = "1day"
backup_keep = 7
```

`serve` then writes an archive whenever the newest one there is older than
`backup_every`, and keeps the newest `backup_keep`. The schedule is read from
the directory, so it holds across restarts. Under the shipped systemd unit only
the state directory is writable, which is why the example is inside it — and a
backup on the disk it backs up survives a bad upgrade, not a dead disk, so copy
the archives off the host. The Maintenance page lists them and, with
`backup = true`, downloads them. From a shell, `kompressor backup --out DIR
--keep 7` does one round of the same.

To have the service copy them off the host itself, point it at an
S3-compatible bucket (AWS S3, MinIO, Cloudflare R2, Backblaze B2, Wasabi):

```toml
[maintenance.s3]
enabled = true
bucket = "my-kompressor-backups"
access_key_id = "AKIA…"
secret_access_key = "…"
# anything but AWS S3:
# endpoint = "https://minio.internal:9000"
# region = "auto"
```

Each scheduled archive is then uploaded, with its `.sha256`, as soon as it is
written; one that could not be (the store was down) is retried every 15
minutes. Sync needs `GetObject` to check an existing archive's remote
checksum against the local file. If the checksum is missing, sync reads the
remote archive to verify its contents before writing the checksum. It leaves conflicting archives alone.
The Maintenance page's *Off-site copy* section tests the connection,
lists the bucket and uploads on demand (it needs `backup = true`, as a
download does). The key is never shown, and `keep` (default 0, all) can prune
the bucket — a lifecycle rule on the bucket is the safer way to expire
archives. To restore, download an archive with any S3 client, check it with
`sha256sum -c`, and run `kompressor restore` as usual.

The same page describes each database — size, write-ahead log, schema version,
the space a vacuum would reclaim — with nothing turned on, along with when
retention last ran and what it removed, how much disk is left, and (*Space*)
which tables the bytes are in. Four actions need `actions = true`: *Check*
runs a full integrity check, *Checkpoint* folds the write-ahead log into the
file, *Vacuum* rewrites the file without its free pages (it needs about twice
the file's size free, and holds writes while it runs) and *Optimize* gathers
the statistics SQLite picks indexes by. The first two also run from a shell:

```bash
kompressor db status --config /etc/kompressor/config.toml
kompressor db check --config /etc/kompressor/config.toml
kompressor db checkpoint --config /etc/kompressor/config.toml
```

`db check` exits 1 if a database is damaged, so a scheduled job can alarm on it.

Every check, checkpoint, vacuum, optimize, trim, delete and verification is
recorded — from the page or the schedule — and the page shows each database's
last of each and the recent history; the record survives restarts and erases.
The top of the page says what is running: version and commit, uptime, the
binary, and a warning when an upgrade was installed and the service not
restarted.

`stats.db` is mostly each request's copy of the effective settings. *Trim or
delete statistics* empties that copy (the requests and every analysis breakdown
stay), or deletes the requests themselves — before a day, of a tenant, or of
one `run_id`/`experiment_id`. Always preview first; deleting needs
`erase = true` and the phrase `delete statistics`, trimming needs only
`actions = true`. To trim continuously, set in `[stats]`:

```toml
context_retention_days = 14
```

`serve` refreshes the planner's statistics daily (`optimize_every = "1day"`),
and new `refs.db` files hand freed pages back after each sweep; *Vacuum* on an
older `refs.db` converts it once.

The page ends with a danger zone: *Nuke all stats* deletes every statistic
recorded, for every tenant, and leaves the fragments and the record of backups
alone. It is off unless `erase = true`, asks twice, and can only be undone by
restoring a backup — take one first.

Every backup — scheduled, downloaded, or taken with `kompressor backup` — is
recorded, and the Maintenance page shows when the last one was and the recent
history. The Health page carries it as a check: with a schedule it warns when
the last backup is older than twice `backup_every` (one was missed), and you
can set the age yourself with `backup_max_age = "7days"`. With neither, the age
is shown and not judged.

Each scheduled archive (and each from `kompressor backup --out DIR`) has a
`<name>.sha256` beside it; check a copy anywhere with `sha256sum -c`. *Verify*
on the page checks an archive as a restore would — checksum, manifest and a
full integrity check of each database — without stopping anything.

To restore, stop the service and run, on the host:

```bash
kompressor restore kompressor-backup-20261120-071530.tar.gz --config /etc/kompressor/config.toml
```

That is a rehearsal: the archive is checked in full — it is a backup this build
can read, each database in it passes an integrity check — and what would happen
is printed. Nothing changes until you add `--yes`. Then each existing database
is moved aside to `<name>.before-restore-<time>`, never deleted, and the
restored one takes its place with the same owner and permissions. `--only
stats.db` or `--only refs.db` restores one and leaves the other. It refuses to
run while the service has the databases open. An older database is migrated
when the service starts; one written by a newer build is refused.

You will find an empty `<name>.restore-lock` beside each database once the
service has started. Leave it there, even while nothing is running. The
service holds a shared lock on it and a restore an exclusive one. The lock is
released when the process exits, even if it is killed, so an empty file left
behind does not mean anything is still running. It is never deleted on
purpose: a process that deleted it could let the next start lock a new file
while a restore still holds the old one, and both would then use the database.
Deleting it while the service or a restore is running allows exactly that.
A `<name>.restore-pending` file means a restore was interrupted. The next
start, or the next `restore --yes`, puts the original database back and
removes it; run the restore again afterwards. A rehearsal refuses to run
until that has happened.

---

## 4. MCP

Gives an agent runtime the retrieve tool directly, for setups where the proxy is
not in the path.

```bash
kompressor serve --mcp --config kompressor.toml
```

```console
$ curl -s localhost:8817/mcp -H 'content-type: application/json' \
      -H 'accept: application/json, text/event-stream' \
      -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | jq -r '.result.tools[].name'
optscale_kompressor_compress
optscale_kompressor_retrieve
…
```

Streamable HTTP, stateless — each POST is independent, so it scales
horizontally without sticky sessions.

---

## 5. The CLI, on a file

No server involved.

```console
$ kompressor detect big.log
content_type  build
confidence    0.85
strategy      log

$ kompressor compress big.log --config kompressor.toml | head -2
2026-09-18 10:00:00 INFO  [worker-0] processed job 0 in 0ms [×280 ref:k_CQGMaWIdTfth]
2026-09-18 10:00:40 INFO  [worker-0] processed job 280 in 280ms
```

18,980 characters to 1,366.

Recoverable CLI compression retains fragments in the configured SQLite
`refs.path`, under the anonymous tenant, before printing their handles. The
default path is `data/refs.db`. `retrieve` reads the same configuration
`compress` wrote under — the same `--config` file, or the same discovered one —
so a handle resolves without naming a store at all; `--refs` overrides that
path when you want to read a store the configuration does not name. A memory
backend or a failed retention check returns the original payload, with no new
handles, because fragments must survive the compression process exiting.

When a payload does *not* compress and you want to know why, `--explain` reports
every decision — the detected type, which reading won, and whether the
accounting guard refused the result:

```bash
kompressor compress mystery.txt --explain
```

Add `--show-output` to see the compressed payload itself on standard error,
numbered, with every omission marker and its handle highlighted. Colour goes to
standard error only, when it is a terminal (`--color always|never` to choose);
the payload on standard output is never touched:

```bash
kompressor compress mystery.txt --explain --show-output
```

Fetch a fragment back without a server, narrowing it so you pay for what you
need rather than the whole thing:

```console
$ kompressor retrieve k_CQGMaWIdTfth --refs data/refs.sqlite --lines 1:2
2026-09-18 10:00:01 INFO  [worker-1] processed job 1 in 1ms
2026-09-18 10:00:02 INFO  [worker-2] processed job 2 in 2ms
```

The proxy keeps its injected retrieval tool private in both buffered and
streamed mixed-tool responses, while preserving client tool calls. A model
that keeps requesting retrieval after two budget refusals receives a 502 error
in buffered mode or a provider-format SSE error in streaming mode. Failed
hidden rounds also end as errors, without a successful completion marker.

`--pointer` takes an RFC 6901 pointer into a JSON fragment; `--grep` returns
matching lines with two lines of context.

---

## 6. Modes

| Mode | What it promises | Use it when |
|---|---|---|
| `recoverable` **(default)** | Elides, and keeps every removed fragment behind a handle | Something can retrieve — the proxy, or an agent with the MCP tool |
| `aggressive` | Elides, retains nothing; every elision still carries a marker | Nothing can retrieve, and you would rather have the tokens |
| `lossless` | Only reversible transforms; nothing is dropped | The payload has to survive intact |

```bash
kompressor wrap claude --mode aggressive
kompressor compress big.log --mode lossless
```

Recoverable is only useful when something can fetch a handle back. Through the
proxy that is automatic. Through the bare API with no retriever, prefer
`aggressive` — the handles would be minted and never used.

---

## 7. Reading the savings honestly

Gross savings are not the number that matters. Here is the same session as
above, after retrieving the fragment back once:

```console
$ kompressor stats summary --stats data/stats.sqlite
tenant
requests            1
messages            2 total, 1 compressed
tokens              8770 in, 635 out
saved gross         8135
retrieved back      8145 over 1 retrievals (1 hits, 100.0% hit rate)
saved net           -10
```

**Net is negative.** Compression removed 8,135 tokens and the retrieval put
8,145 back — the whole fragment, plus framing. That is the failure mode
`recoverable` has and `aggressive` does not, and it is why `saved_net` is
reported next to `saved_gross` rather than left for someone to work out.

Two things keep net positive in practice: the model usually asks for a fraction
of what was elided, and ranged retrieval (`--lines`, `--pointer`, `--grep`) puts
back only the part it asked about. An unnarrowed retrieve loop can cost more
than the compression saved.

Also: a windowed sum of gross over-counts on agent traffic, because every turn
re-compresses the same growing history and the same bytes are credited each
time. Measured per-turn savings on real workloads have come out roughly an order
of magnitude below the windowed headline.

```bash
kompressor stats by-type    --stats data/stats.sqlite   # which compressors are earning
kompressor stats retrievals --stats data/stats.sqlite   # hits, expiries, tokens put back
kompressor stats request ID --stats data/stats.sqlite   # one request, end to end
kompressor stats report     --stats data/stats.sqlite > report.html   # all of it, one page
```

---

## 8. Configuration

A file is found at `$KOMPRESSOR_CONFIG`, then `./kompressor.toml`, then
`$XDG_CONFIG_HOME/kompressor/config.toml`. Any key can also be set as
`KOMPRESSOR__SECTION__KEY` (**two** underscores), which wins over the file.

```bash
kompressor check-config --config kompressor.toml   # the effective result, secrets redacted
```

A working starting point:

```toml
[engine]
mode = "recoverable"
min_compress_chars = 512        # payloads under this are left alone
ref_ttl_seconds = 3600          # idle window, restarted on every read

[refs]
backend = "sqlite"              # sqlite | memory
path = "data/refs.sqlite"

[stats]
path = "data/stats.sqlite"

[proxy]
min_tokens = 512                # skip the compression hop below this
```

Per-session overrides without touching the file:

```bash
KOMPRESSOR__ENGINE__MODE=aggressive kompressor wrap claude
```

**Overlays.** A file `NAME.toml` is read together with every `*.toml` in
`NAME.d/` beside it, in file-name order, later files winning: tables merge key
by key, `[[proxy.upstreams]]` and `[[mcp.servers]]` entries by `name`.
`check-config` names each overlay it read on standard error. `kompressor setup`
owns `50-setup.toml` there and nothing else ([SETUP.md](SETUP.md)).

**Paths are never expanded.** `$HOME` and `~` in a TOML path are taken
literally — a `path = "$HOME/.local/share/kompressor/refs.db"` creates a
directory *called* `$HOME` under whatever the working directory happens to be.
Write absolute paths, or let a service template substitute them at install time
(below).

---

## 9. Running it as a service

Two shapes, for two different jobs. `kompressor setup` installs the first when
no service exists, and points the agents at whichever one does
([SETUP.md](SETUP.md)).

**A user service**, for a proxy the agents on your own login talk to. It runs as
you, reads and writes only your files, and needs no root:

```bash
scripts/service/install.sh            # write config + unit, enable, start
systemctl --user status kompressor
scripts/service/uninstall.sh          # --purge also removes config and state
```

The installer resolves `$HOME` itself and writes absolute paths into
`$XDG_CONFIG_HOME/kompressor/config.toml`, validates the result with
`check-config` *before* enabling anything — a unit that starts and then dies on
a bad config is a worse outcome than a failure while the message is still on
your terminal — and refuses to overwrite an existing config without `--force`.

A user service stops when your last session ends. `loginctl enable-linger $USER`
keeps it running while you are logged out.

**A system service**, for a machine-wide daemon. `make deb` and `make rpm` build packages
that installs the binary, `/etc/kompressor/config.toml` (as a conffile, so an
upgrade will not overwrite your edits), and a unit that runs as an unprivileged
`kompressor` user with its state in `/var/lib/kompressor`.

**A static package**, for a machine whose libc you do not control.
`make deb-static` and `make rpm-static` build the same two packages from a
statically linked musl binary. They install the same files and run the same
unit; the difference is that neither depends on a libc, so both install on a
distribution older than the one you built them on.

The ordinary `make deb` and `make rpm` record the *build host's* glibc as a
minimum — build on a current Ubuntu and the packages refuse to install on
anything a few years older, which is only ever discovered on the far machine.
Measured on this build: the glibc `.deb` demands `libc6 (>= 2.39)` and will not
install on Debian 11, and the glibc `.rpm` demands seven `GLIBC_2.29`-and-later
symbol versions and will not install on Rocky Linux 8. Both static packages
install and run on those same two images.

They need the Rust musl target and a musl C compiler (the tree-sitter grammars
are C):

```bash
rustup target add x86_64-unknown-linux-musl
sudo apt install musl-tools
make deb-static        # target/debian-static/kompressor_<version>-static_<arch>.deb
make rpm-static        # target/generate-rpm-static/kompressor-<version>-static.<arch>.rpm
```

The filename is the only place the difference shows. The **package** name and
version are the same as the glibc build's, deliberately, so `dpkg`/`rpm` treat
the two as one program and moving between them works in either direction. To
check which one you have:

```bash
dpkg-deb -f <file> Depends          # static: just `adduser`
rpm -qp --requires <file>           # static: no libc.so.6 lines
```

**All of them at once**, when you are cutting a release rather than installing
on one machine:

```bash
make all
```

That runs every packaging target the host can run — both binaries, both `.deb`s,
both `.rpm`s, the container image, the macOS `.pkg` and the Windows `.exe` and
installer — and collects the results
into `target/dist` with a `SHA256SUMS` beside them. No host has a C toolchain
for every target, so each leg is probed first: what cannot be built here is
listed at the end with the command that would enable it, instead of failing
somewhere inside a linker. Skips are reported but do not fail the run; `make all
STRICT=1` makes them fail it, which is what a release build wants.

The config is installed **world-readable** (`0644 root:root`). Nothing in the
shipped file is a credential — every upstream sets `forward_auth = true`, so the
caller's own key is forwarded and none is stored — and an operator has to be
able to read where traffic is being sent. **If you add a secret** (an `[auth]`
token, or an upstream key with `forward_auth = false`), tighten it at the same
time; the service account is in the `kompressor` group, so this keeps working:

```bash
sudo chown root:kompressor /etc/kompressor/config.toml
sudo chmod 0640 /etc/kompressor/config.toml
```

An upgrade keeps the owner and mode you set.

The state directory is world-readable too (`0755`, with `UMask=0022` giving
`0644` databases), so `kompressor stats` against the system deployment needs no
`sudo`. That is a deliberate trade and worth knowing: **`refs.db` holds the
content the engine elided** — source, logs, command output — so every local
account on the machine can read it. On a shared host, set `StateDirectoryMode=0750`
and `UMask=0027` in the unit and add the people who need it to the `kompressor`
group.

**On macOS**, `make macos-pkg-docker` builds a `.pkg`. [`MACOS.md`](MACOS.md)
is the step-by-step version of this with Codex wiring included. It cross-compiles in a
container, so the machine building it needs Docker and not a Mac — zig supplies
the macOS libc stubs, and `xar` and `mkbom` are open-source readers of the two
container formats a `.pkg` is made of. Nothing Apple-proprietary is involved.

```bash
sudo installer -pkg target/macos/kompressor-*-universal2.pkg -target /
```

Not a double-click: the package is **unsigned**, so Gatekeeper refuses one.
Right-click → Open works too. Signing needs an Apple Developer ID.

It installs a **LaunchAgent**, not a LaunchDaemon — the same decision as the
systemd *user* unit, for the same reason: the proxy serves the agents in a login
session and reads that user's config, which a root daemon has no business doing.
Two consequences worth knowing:

* it starts at **login**, not at boot, and does not run while you are logged
  out. There is no `enable-linger` equivalent;
* the config lands at `~/.config/kompressor/config.toml`, which **is** on the
  loader's search path — so unlike the Linux system service below, a bare
  `kompressor stats` finds the right store with no flags and no `sudo`.

State goes to `~/Library/Application Support/kompressor/`, logs to
`~/Library/Logs/kompressor.log`. `launchctl print gui/$(id -u)/com.kompressor.proxy`
says whether it is loaded; `launchctl bootout gui/$(id -u)/com.kompressor.proxy`
stops it until next login, and `launchctl disable` stops it for good.

**On Windows**, `make win` cross-builds `kompressor.exe` and `make win-installer`
wraps it in a setup program. Both run in a container, so the machine building
them needs Docker and not Windows: mingw-w64 compiles it, NSIS packages it, and
the binary depends only on DLLs every Windows 10 and 11 already has.

```bash
make win-installer
```

That leaves `target/windows/kompressor-<version>-x86_64-setup.exe` beside the
bare `kompressor-<version>-x86_64-windows.exe`. The installer asks on its first
page how to install:

* **for the current user** — no administrator rights. The binary
  goes to `%LOCALAPPDATA%\Programs\kompressor`, which is added to your `PATH`.
* **as a system service** (the default; untick the box for the user install) —
  asks for administrator rights. The binary always
  goes to `Program Files\kompressor` (no folder choice), which is added to the
  system `PATH`; a default config is written to `%ProgramData%\kompressor\config.toml`;
  and the *OptScale Kompressor* service, run by [WinSW](https://github.com/winsw/winsw)
  as `LocalService`, starts now and with Windows.

Either way it registers an uninstaller under *Installed apps*, which takes the
binary and the `PATH` entry back out (and the service), keeps the config and the
data, and lists where they are on its last page. `/S` installs silently for the user (a silent install never asks for elevation);
`/S /SYSTEM`, from an elevated prompt, installs the service.

Without the installer, `cargo install --path crates/kompressor-cli --locked`
builds it on Windows itself. [`WINDOWS.md`](WINDOWS.md) is the step-by-step
version, including where to put the config so the loader finds it — `~` there
is `%USERPROFILE%`, since PowerShell and cmd do not set `HOME`.

**Claude Desktop and the Codex app on Windows** need the proxy running all the
time, which is what the service is for; its configuration already enables both.
Claude Desktop goes through the intercept listener on `127.0.0.1:8840`: copy
`%ProgramData%\kompressor\ca\ca.pem` out of its administrator-only folder and
set `HTTPS_PROXY`, `NODE_EXTRA_CA_CERTS` and `CLAUDE_CODE_TETHER_LIVE=0` in
`%USERPROFILE%\.claude\settings.json`. The Codex app takes
`openai_base_url = "http://127.0.0.1:8817/backend-api/codex"` at the top of
`%USERPROFILE%\.codex\config.toml`, which the Codex CLI reads too. Both are
written out, with checks and caveats, in [`WINDOWS.md`](WINDOWS.md) §5 and §6.

### Upgrading

Installing a newer package over an older one. Both routes keep your
configuration and your data; the stores migrate on the first start afterwards.

**The `.deb`** — `sudo dpkg -i kompressor_*.deb`, or `sudo apt install ./kompressor_*.deb`:

* `/etc/kompressor/config.toml` is a conffile, so your edits are kept. dpkg only
  asks what to do when the *shipped* default changed as well, and when it does
  it leaves the other version beside it as `.dpkg-dist` or `.dpkg-old`;
* `/var/lib/kompressor` is not touched. `refs.db` carries over, so a handle a
  live conversation still holds keeps resolving across the upgrade, and
  `stats.db` keeps its history;
* the unit is **restarted**, not merely reloaded, so the new binary is the one
  serving when `dpkg` returns;
* the statistics schema migrates on that first start, one transaction per step.

**The `.pkg`** — `sudo installer -pkg kompressor-*-universal2.pkg -target /`:

* the package identifier is the same in every release (`com.kompressor.cli`), so
  Installer upgrades the component rather than leaving two copies;
* `~/.config/kompressor/config.toml` is written only when it does not already
  exist, so your edits survive;
* `~/Library/LaunchAgents/com.kompressor.proxy.plist` is **regenerated every
  time**. It is a template with your home directory substituted in, so changes
  made to it directly do not survive an upgrade — change the config, not the
  plist;
* `~/Library/Application Support/kompressor/` is left alone, and migrates on the
  first start like the Linux one;
* the agent is `bootout`ed and `bootstrap`ped again, so the new binary is
  running when the installer finishes rather than at the next login.

### Removing it

Four install routes, four removals. All of them leave the **fragment store**
alone unless you say otherwise — deleting it is not tidying up: a handle a
conversation still holds stops resolving, so an agent mid-task loses what was
elided from it.

**The systemd user service:**

```bash
scripts/service/uninstall.sh            # stop, disable, remove the unit
scripts/service/uninstall.sh --purge    # and the config and state as well
```

**The `.deb`.** `remove` keeps `/etc/kompressor` and `/var/lib/kompressor`;
`purge` removes both along with the service account:

```bash
sudo apt remove kompressor      # or: sudo apt purge kompressor
```

**The `.rpm`.** RPM has no purge/remove distinction, so an ordinary `remove`
is the only removal there is — which is why it deliberately keeps the state and
tells you the command instead of running it:

```bash
sudo dnf remove kompressor
sudo rm -rf /var/lib/kompressor && sudo userdel kompressor && sudo groupdel kompressor
```

**The macOS `.pkg`.** macOS has no uninstall verb, so this is by hand. Unload
the agent first, then the files, then the receipt:

```bash
launchctl bootout gui/$(id -u)/com.kompressor.proxy
rm ~/Library/LaunchAgents/com.kompressor.proxy.plist
sudo rm -rf /usr/local/bin/kompressor /usr/local/share/kompressor /usr/local/share/doc/kompressor
sudo pkgutil --forget com.kompressor.cli
```

`pkgutil --forget` only drops the receipt — it never deletes a file, which is
why the `rm`s come first. `pkgutil --files com.kompressor.cli` lists what the
package placed, if you would rather check before removing. Your config, state
and logs are left: `~/.config/kompressor`, `~/Library/Application Support/kompressor`
and `~/Library/Logs/kompressor.log`.

### Reading the stats of a system service

`/etc` is **not** on the configuration search path. The loader looks in exactly
three places, first match wins:

| | |
|---|---|
| 1 | `$KOMPRESSOR_CONFIG` |
| 2 | `./kompressor.toml` — the working directory |
| 3 | `$XDG_CONFIG_HOME/kompressor/config.toml`, or `~/.config/kompressor/config.toml` when that variable is unset |

`/etc/kompressor/config.toml` appears nowhere in that list: the service reads it
only because the unit passes `--config` explicitly. `kompressor stats` is the
one command that looks there too, and only when the search path found nothing.
If you also have a user config it finds *that* one, and when its store exists
it answers from the wrong store without saying so:

```bash
$ kompressor stats summary      # with a user config present
requests   6                    # your own store, not /var/lib/kompressor
```

A user config whose store does *not* exist (left over from running the service
by hand before installing the package) gives way to the system one, and says so
on stderr:

```text
kompressor: ~/.config/kompressor/config.toml names ~/.local/share/kompressor/stats.db,
which does not exist; reading /var/lib/kompressor/stats.db from /etc/kompressor/config.toml instead.
```

Three ways to ask the right one:

```bash
# the search path's first entry, so no flag is needed
KOMPRESSOR_CONFIG=/etc/kompressor/config.toml kompressor stats summary

# or skip configuration entirely
kompressor stats --stats /var/lib/kompressor/stats.db summary

# or name it explicitly
kompressor stats --config /etc/kompressor/config.toml summary
```

Exporting `KOMPRESSOR_CONFIG` in a shell rc makes the first one the default —
at the cost of shadowing your *user* store for every invocation, which is the
same trap pointing the other way.

Two more properties of that order are worth knowing before they surprise you.
`$KOMPRESSOR_CONFIG` is used **even when the file does not exist**, and the
error names the path — deliberately, so a typo in an explicit setting is
reported rather than silently falling through to a different file and answering
from the wrong store. And entry 2 means the directory you are standing in can
decide the answer: `kompressor stats summary` run inside a checkout that happens
to contain a `kompressor.toml` reads a different database than the same command
run from your home directory. Whichever file wins, `KOMPRESSOR__*` environment
variables are layered over it, so a setting can differ from the file without the
file being wrong.

No `sudo` is needed for any of them. The packaged unit ships
`StateDirectoryMode=0755` and `UMask=0022`, so both databases land `0644` — the
deliberate trade described above, and the reason the commands here are plain
`kompressor` rather than `sudo kompressor`. It also means every local account
can read `refs.db`, which holds the content the engine elided. On a shared host,
tighten the unit to `StateDirectoryMode=0750` and `UMask=0027`, add the people
who need it to the `kompressor` group, and these commands then need that
membership rather than `sudo`.

---

## 10. When something is wrong

**The agent works but nothing is compressed.** It is talking to the provider
directly. Check the variable actually reached it — `kompressor wrap … --print`
shows what would be set — and that your tool reads that name rather than another.

**`the proxy did not answer /healthz`.** The log path is in the error. Most
often the port is taken by something else (`--port` picks another) or the
configuration failed to validate (`kompressor check-config`).

**Everything 404s through the proxy.** No upstream matched. `proxy.upstreams` is
empty by default, and `wrap` only mounts the providers of the agent it knows —
so a hand-rolled `--env` wrap needs its upstream in the config.

**Everything works but nothing is compressed.** Check whether the mount sets
`api_family = "passthrough"`, whether the endpoint is recognised, and whether
the client pinned the whole prompt. `kompressor check-config` prints the
effective family.

**An Anthropic request reached OpenAI.** Check the mount prefixes and the
forwarded path; the most specific matching path prefix wins.

**A settings file still points at a dead proxy.** `kompressor unwrap claude`.

**Where things live.** `$KOMPRESSOR_HOME` (default `~/.kompressor`) holds
`run/` — generated configs and the client markers that reference-count a shared
proxy — and `logs/proxy-<port>.log`. Fragments and statistics are separate, under
the `refs.path` and `stats.path` in your configuration.
