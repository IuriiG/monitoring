# Alerts of data-project through this monitor

`data-project` uses healthchecks.io. The monitor speaks the same API, so these are the changes there.
They are not made yet.

1. **API key.** Save the value of `API_KEY` from `/etc/resource-monitor/secrets.env` where
   `infra/17-setup-alerts.sh` saves the healthchecks.io key: `/etc/tracker/secrets/healthchecks_api_key`.
2. **`infra/20-deploy.sh`**, where it creates one alert per collector:
   - `https://healthchecks.io/api/v3/checks/` → `http://127.0.0.1:8085/api/v3/checks/`
   - accept `http://127.0.0.1:8085/ping/*` as ping address instead of `https://hc-ping.com/*`
3. **`infra/17-setup-alerts.sh`** asks for the addresses of `backup`, `manifest` and `restore-test`
   and accepts only `https://hc-ping.com/...`. Create these three through the API instead, with the slugs
   `tracker-backup`, `tracker-manifest` and `tracker-restore-test` (the last with `"timeout": 604800`).
   Save the `ping_url` of each answer to `/etc/tracker/secrets/ping_backup`, `ping_manifest` and
   `ping_restore-test`, readable by root only. `ping.sh` reads these files: without them a job has no
   alert, and with the old addresses it still reports to healthchecks.io.
4. **Nothing to change** in `ping.sh` and `job-ended.sh`: success and `/fail` work as before, and the
   answer is `OK`.

Optional: send "something new" (exit code 4 of a collector) as its own message with
`POST /api/v1/notify`, instead of turning an alert red.

## Do not lose the alert for a dead server

healthchecks.io tells you when the whole server is down, because it runs elsewhere. This monitor cannot.
Before the data project stops using healthchecks.io, set `WATCHDOG_URL` in
`/etc/resource-monitor/secrets.env` to one healthchecks.io check (see the README).

A collector that was removed should also be deleted: `DELETE /api/v3/checks/tracker-collect-NAME`.
