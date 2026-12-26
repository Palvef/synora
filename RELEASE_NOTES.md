# Synora 0.2.7

## Runtime and storage

- Stop resource sampling when a run ends. Bound live log uploads, skip unchanged tails and avoid repeated storage scans during heartbeats.
- Index recent runs and logs for faster status JSON and history reads on SQLite and PostgreSQL. Reduce redundant lease writes and metrics processing.
- Read HTTP listings in bounded chunks and batch local metadata checks. Incomplete listings stop cleanup.
- Apply rsync file filters in both passes. The final pass still publishes repository metadata and performs deletions.
- Place native provider processes in delegated cgroups before execution and report peak memory after exit.

## Console and access

- Open the console with `synora tui`. On a worker-only host it can use the connection in `/etc/synora/worker.toml`. Use number keys or F1–F6 to navigate, `f` to inspect issues, `l` for logs and `?` for help. Scroll back to pause live logs or press `End` to resume.
- Distinguish configured workers from previous assignments. Confirm stops and removals. Validate edits against the active include tree, preserve untouched keys and reject stale saves.
- Require `jobs.spec.read` for full job definitions and `jobs.delete` to delete a job, both granted to admins by default. Hide credentials and signed query parameters in upstream summaries.
- Validate worker credentials, manager URL and concurrency in the console, `synora check` and the worker. Protect referenced proxies from CLI deletion.
- Register WARP only on explicit confirmation in the proxy panel. Share probe results with the scheduler. Reload proxy listeners and authentication with the configuration, reject port conflicts and bound incoming proxy handshakes.
- Keep local credentials on their configured endpoint and omit sensitive values from rejected reload messages. Update Rust dependencies including SQLite, Tokio, HTTP, JSON and certificate handling.

## Synchronization images

- Stream APT package indexes, use HTTPS for Tailscale and share debug-package filters while retaining regular RPM names.
- Bound Nix closure queries, keep download slots busy and retain published channels when the official cache confirms a missing path.
- Keep Git maintenance in the foreground and support a per-repository `synora.syncTimeout=unlimited` opt-in. Bound AOSP repacks, retry transient AOSP proxy failures and evict stale PyPI cache entries.

## Upgrade

1. Back up the database. The manager builds history indexes on first startup. Allow time and disk space for this migration.
2. For remote workers using a manager-local SOCKS proxy, set `expose` to a reachable private manager address and restrict access to trusted workers. The new default is `127.0.0.1:14000`. Existing explicit binds are preserved. Invalid `expose_auth` now fails validation.
3. Install the updated `deploy/systemd/synora-worker.service` on systemd 254+ with cgroup v2, reload systemd and restart the workers. In-process HTTP jobs share the worker's resource limits.
4. Replace any old `synora-tui` invocation with `synora tui`. Pull updated synchronization images from GHCR.

Linux binaries require Ubuntu 24.04 / glibc 2.39 or newer.
