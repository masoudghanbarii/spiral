"""Server contract tests: loopback-only binding (foreign bind refused with
exit 2), CLI/env options plumbing, and a live HTTP round-trip on an
ephemeral port. Runs in CI only (hardware rule: no pytest on the local Mac)."""

import http.client
import json
import threading

import pytest

import agent_dashboard as server


def make_options(tmp_path, daemon_log=None, ledger=None):
    return {
        "port": 0,
        "bind": "127.0.0.1",
        "ledger": str(ledger) if ledger else "",
        "logs_dir": "",
        "daemon_log": str(daemon_log) if daemon_log else "",
        "daemon_dir": "",
        "daemon_dir_hint": "",
    }


# ------------------------------------------------------------- bind policy

def test_resolve_bind_allows_only_loopback():
    for host in ("", "127.0.0.1", "localhost", " localhost "):
        assert server.resolve_bind(host) == "127.0.0.1"


@pytest.mark.parametrize("host", ["0.0.0.0", "::", "::1", "192.168.1.10",
                                  "example.com"])
def test_refuses_foreign_bind(host):
    with pytest.raises(SystemExit) as exc:
        server.resolve_bind(host)
    assert exc.value.code == 2


def test_constructor_refuses_foreign_bind(tmp_path):
    options = make_options(tmp_path)
    with pytest.raises(SystemExit) as exc:
        server.AgentDashboard(("0.0.0.0", 0), options)
    assert exc.value.code == 2


# --------------------------------------------------------- options plumbing

def test_load_options_env_overrides_won_by_cli():
    env = {"AGENT_DASHBOARD_PORT": "7000",
           "AGENT_DASHBOARD_LEDGER": "/env/ledger.json",
           "AGENT_DASHBOARD_DAEMON_LOG": "/env/daemon.jsonl",
           "AGENT_DASHBOARD_LOGS_DIR": "/env/logs",
           "AGENT_DASHBOARD_BIND": "127.0.0.1"}
    opts = server.load_options(["--port", "9001"], env=env)
    assert opts["port"] == 9001               # CLI beats env
    assert opts["ledger"] == "/env/ledger.json"
    assert opts["daemon_log"] == "/env/daemon.jsonl"
    assert opts["logs_dir"] == "/env/logs"

    opts2 = server.load_options([], env=env)
    assert opts2["port"] == 7000              # env wins when no flag
    assert opts2["bind"] == "127.0.0.1"


# ------------------------------------------------------- discovery helpers

def test_discover_sources_ledger_candidates(tmp_path):
    daemon_dir = tmp_path / "issue-agent"
    logs = daemon_dir / "logs"
    logs.mkdir(parents=True)
    (logs / "daemon.jsonl").write_text("")
    state = daemon_dir / "state"
    state.mkdir()
    (state / "ledger.json").write_text("{}")
    options = make_options(tmp_path, daemon_log="", ledger="")
    options["daemon_dir"] = str(daemon_dir)
    log_paths, ledger_sources = server.discover_sources(options)
    assert any(p.endswith("logs/daemon.jsonl") for p in log_paths)
    assert ledger_sources and ledger_sources[0]["path"] == \
        str(state / "ledger.json")
    assert ledger_sources[0]["used"] is True and ledger_sources[0]["exists"]


# --------------------------------------------------------- live HTTP round

def _start_server(tmp_path, options):
    httpd = server.AgentDashboard(("127.0.0.1", 0), options)
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    return httpd, thread


def _get(httpd, path):
    conn = http.client.HTTPConnection("127.0.0.1", httpd.server_address[1],
                                      timeout=10)
    try:
        conn.request("GET", path)
        resp = conn.getresponse()
        return resp.status, resp.read(), dict(resp.getheaders())
    finally:
        conn.close()


def test_bound_host_is_loopback_and_api_contract(tmp_path):
    log = tmp_path / "daemon.jsonl"
    log.write_text("\n".join([
        json.dumps({"ts": "2026-12-09T21:49:28+00:00", "kind": "queued",
                    "event": "issues", "repo": "masoudghanbarii/R",
                    "issue": 38, "action": "opened", "delivery": "dl",
                    "queue_size": 1}),
        json.dumps({"ts": "2026-12-09T21:52:31+00:00", "kind": "run_started",
                    "run_id": 6, "repo": "masoudghanbarii/R", "issue": 38,
                    "event": "issues", "action": "opened",
                    "models": ["ollama-cloud/m", "llamacpp/q"],
                    "log": "/x/20261209T215231Z-run6-R-i38.log"}),
        json.dumps({"ts": "2026-12-09T21:52:31+00:00", "kind": "started",
                    "version": 1, "repos": 7, "model_chain": ["m"],
                    "pid": 30635}),
        "not json on purpose",
    ]) + "\n")
    ledger = tmp_path / "ledger.json"
    ledger.write_text(json.dumps(
        {"deliveries": {"dl": 1}, "issue_last_run": {"masoudghanbarii/R#38": 1},
         "runs": []}))

    httpd, thread = _start_server(
        tmp_path, make_options(tmp_path, daemon_log=log, ledger=ledger))
    try:
        host, port = httpd.server_address[:2]
        assert host == "127.0.0.1"               # bound loopback, always

        status, body, headers = _get(httpd, "/api/lifecycle")
        assert status == 200
        assert headers["Content-Type"].startswith("application/json")
        payload = json.loads(body)
        for key in ("in_flight", "queue", "recent_runs", "stream", "daemon",
                    "parse_errors"):
            assert key in payload
        # fixture run 6 was in-flight at 21:52; `started` line predates it
        assert payload["in_flight"][0]["run_id"] == 6
        assert payload["assignments"]["masoudghanbarii/R#38"]["run_id"] == 6
        assert payload["parse_errors"] == 1      # the garbage line
        assert payload["ledger_stats"]["deliveries_tracked"] == 1
        assert payload["ledger_sources"][0]["used"] is True
        for key in ("health", "last_open", "last_error", "gap_s"):
            assert key in payload["stream"]
        assert payload["stream"]["health"] == "no-data"  # no smee lines

        status, body, headers = _get(httpd, "/")
        assert status == 200
        assert headers["Content-Type"].startswith("text/html")
        assert b"issue-agent" in body and b"lifecycle" in body

        status, _, _ = _get(httpd, "/nope")
        assert status == 404
    finally:
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=10)


def test_missing_sources_no_data_never_a_crash(tmp_path):
    options = make_options(
        tmp_path, daemon_log=tmp_path / "does-not-exist.jsonl",
        ledger=tmp_path / "does-not-exist.json")
    httpd, thread = _start_server(tmp_path, options)
    try:
        status, body, _ = _get(httpd, "/api/lifecycle")
        assert status == 200
        payload = json.loads(body)
        assert payload["in_flight"] == [] and payload["recent_runs"] == []
        assert payload["stream"]["health"] == "no-data"
        assert payload["daemon"] is None
        assert payload["parse_errors"] == 0
    finally:
        httpd.shutdown()
        httpd.server_close()
        thread.join(timeout=10)


# ----------------------------------------------------------------- favicon

def test_page_links_favicon():
    assert 'rel="icon"' in server.PAGE and "/favicon.ico" in server.PAGE


def test_favicon_round_trip_serves_the_coil_logo_png(tmp_path):
    options = make_options(tmp_path)
    httpd, thread = _start_server(tmp_path, options)
    try:
        status, body, headers = _get(httpd, "/favicon.ico")
        assert status == 200
        assert headers.get("Content-Type") == "image/png"
        assert body[:8] == b"\x89PNG\r\n\x1a\n"  # PNG magic — not an error page
    finally:
        httpd.shutdown()


def test_favicon_missing_asset_falls_back_to_contract_404(tmp_path, monkeypatch):
    options = make_options(tmp_path)
    monkeypatch.setattr(server, "FAVICON_PATH", str(tmp_path / "absent.png"))
    httpd, thread = _start_server(tmp_path, options)
    try:
        status, body, headers = _get(httpd, "/favicon.ico")
        assert status == 404
        assert headers.get("Content-Type") == "application/json; charset=utf-8"
        assert json.loads(body.decode("utf-8"))["error"] == "not_found"
    finally:
        httpd.shutdown()
