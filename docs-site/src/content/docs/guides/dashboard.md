---
title: Run the dashboard
description: The loopback-only mission control at :8321 — no login, no egress.
---

```bash
cd ~/repositories/spiral
python3 scripts/agent_dashboard.py --port 8321
```

Open <http://127.0.0.1:8321>. Flags: `--port`, `--bind 127.0.0.1` (any other value refuses with exit 2), `--ledger`, `--logs-dir`, `--daemon-log`, `--daemon-dir`; every flag has an `AGENT_DASHBOARD_*` env override.

The dashboard reads the daemon's `daemon.jsonl`, its rotation and `ledger.json` read-only, renders the run lifecycle, stream health and the delivery-quality rows.
