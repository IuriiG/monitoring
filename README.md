# resource-monitor

A small monitor for a Linux server with alerts and commands in Telegram. One static program, no database,
no runtime to install.

- Alerts when CPU, load, memory, swap, disk or inodes cross a limit, and when they are normal again.
- Alerts when a systemd service stops, and after a restart of the server.
- Watches your jobs like [healthchecks.io](https://healthchecks.io): a job reports to an address; no report
  in time, or a reported failure, gives an alert.
- Set up with one YAML or JSON file: [config.example.yaml](config.example.yaml).

## Install

Make a bot first: in Telegram, talk to `@BotFather` and send `/newbot`.

```bash
./build.sh                                  # makes dist/ for x86 and ARM servers
sudo bash deploy/install.sh                 # this server
bash deploy/push.sh user@host               # another server, over SSH
bash deploy/push.sh user@host my.yaml       # ... with its configuration
```

The first installation asks for the bot token and your chat id. Running it again updates the program
and keeps the settings.

**One bot for several servers:** Telegram lets only one program read what you send to a bot. Set
`commands: true` on one server and `false` on the others; they still send alerts. If every server
should answer `/status`, give each its own bot.

## Change settings

```bash
sudo nano /etc/resource-monitor/config.yaml
sudo resource-monitor check-config && sudo systemctl restart resource-monitor
```

A wrong or unknown key is an error, not ignored. A file without `server_name` uses the host name, so the
same file works on several servers.

## Jobs that report

Add the job to `checks`, restart, and get its address with `sudo resource-monitor urls`. Then:

```bash
curl -fsS -m 10 --retry 5 --retry-connrefused "$URL/start"   # optional
my-job
curl -fsS -m 10 --retry 5 --retry-connrefused "$URL/$?"      # exit status: 0 success, else failure
```

`$URL` is success, `$URL/fail` a failure, `$URL/log` a note only. A POST body of a failure is shown in
the alert. The address contains a secret key.

The monitor listens on `127.0.0.1` only, so only jobs of the same server reach it. The connection is not
encrypted: do not open the port to the internet.

## Telegram commands

| Command | Answer |
|---|---|
| `/help` | what the monitor does on this server, and all commands |
| `/status` | resources with bars, active alerts, services, a count of the jobs, failed systemd units, waiting restart |
| `/alerts` | what is wrong now, and all limits |
| `/checks`, `/checks TEXT` | all jobs, the worst first; only those whose name contains TEXT |
| `/check NAME` | one job: schedule, last success, newest signals |
| `/history` | the newest alerts and recoveries |
| `/top` | processes with the most memory and CPU (names only, no command lines) |
| `/mute 2h`, `/unmute` | hold alerts for a time |
| `/pause NAME`, `/resume NAME` | stop expecting a job |

Only the chats in `chat_ids` are answered. In a group, every member of the group can use them.
For a daily summary set `report` in the file.

## REST API

Every request needs the header `X-Api-Key`. The key is `API_KEY` in `/etc/resource-monitor/secrets.env`;
without it the API is closed. `install.sh` makes one.

| Request | What it does |
|---|---|
| `GET /api/v3/checks/` | all jobs |
| `POST /api/v3/checks/` | create a job; with `"unique": ["slug"]` change it if it exists |
| `GET`, `POST`, `DELETE /api/v3/checks/SLUG` | read, change, delete |
| `POST /api/v3/checks/SLUG/pause`, `.../resume` | stop expecting it, expect it again |
| `GET /api/v3/checks/SLUG/pings/` | the newest 10 signals |
| `GET /api/v1/status` | resources, services, active alerts, newest events |
| `POST /api/v1/notify` | send a message: `{"title": "...", "message": "...", "level": "info"}` |

`/api/v3/` follows the [management API of healthchecks.io](https://healthchecks.io/docs/api/) with these
differences: the identifier of a job is its slug; the fields are `name`, `slug`, `tags`, `desc`,
`timeout`, `grace`, `schedule`, `tz` and `unique` (`channels` and others are ignored). Jobs of the
configuration file can be read and paused, not changed. `level` is `info`, `success`, `warning` or `error`.

```bash
KEY=...   # API_KEY
curl -sS -H "X-Api-Key: $KEY" --json '{"slug": "import", "timeout": 86400, "grace": 3600, "unique": ["slug"]}' \
  http://127.0.0.1:8085/api/v3/checks/
curl -sS -H "X-Api-Key: $KEY" http://127.0.0.1:8085/api/v1/status
curl -sS -H "X-Api-Key: $KEY" --json '{"title": "New list", "message": "12 rows", "level": "success"}' \
  http://127.0.0.1:8085/api/v1/notify
```

A real script should not put the key in the command line, where other users can see it:
`printf 'header = "X-Api-Key: %s"\n' "$KEY" | curl --config - ...`.

To use it from the data project, see [docs/data-project.md](docs/data-project.md).

## When the whole server is down

A monitor cannot report that its own server is down. Make an outside check, for example at
healthchecks.io, add `WATCHDOG_URL=https://...` to `/etc/resource-monitor/secrets.env` and restart. The
monitor calls it every `interval`, and the outside service alerts you when the calls stop.

## Develop

`./build.sh test` runs the format check, the linter and the tests. It needs rustup with the targets
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, and in `.venv` the Python packages
`ziglang` and `cargo-zigbuild`, which are only tools for building.
