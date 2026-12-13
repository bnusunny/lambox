"""A stub git token vendor for the credential-broker probe (tools/e2e/git_probe.py). Test only.

A real vendor holds the host's long-lived secret (a GitHub App's private key, say) and mints a
token scoped to `repositories` with `permissions`. This one mints a random string, so the probe
can check what reaches git without a real host. It refuses any repository named `*/denied`, so
the probe can see a vendor refusal, and its tokens live `LAMBOX_STUB_TTL` seconds, so the probe can
see the broker renew one.
"""
import datetime
import os
import secrets


def handler(event, context):
    repos = event.get("repositories") or []
    if any(r.endswith("/denied") for r in repos):
        return {"error": f"the stub vendor refuses {', '.join(repos)}"}
    ttl = int(os.environ.get("LAMBOX_STUB_TTL", "3600"))
    expires = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=ttl)
    print({"host": event.get("host"), "repositories": repos, "permissions": event.get("permissions"),
           "session": event.get("session"), "microvm_id": event.get("microvm_id")})
    return {
        "username": "x-access-token",
        "password": "stub_" + secrets.token_hex(16),
        "expires_at": expires.strftime("%Y-%m-%dT%H:%M:%SZ"),
    }
