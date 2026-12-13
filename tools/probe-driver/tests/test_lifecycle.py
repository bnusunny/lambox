"""The helpers of lifecycle.py that need no AWS. The experiments themselves run against the
service and are not tested here."""

from lambox_probe_driver import lifecycle


class FakeClient:
    def __init__(self, states):
        self._states = list(states)
        self.calls = 0

    def get_microvm(self, microvmIdentifier):
        self.calls += 1
        state = self._states.pop(0) if len(self._states) > 1 else self._states[0]
        return {"state": state, "stateReason": "boom" if state == "TERMINATED" else None}


def test_changes_keeps_only_transitions():
    samples = [(0, "RUNNING", ""), (1, "RUNNING", ""), (2, "SUSPENDING", ""), (3, "SUSPENDING", ""), (4, "SUSPENDED", "")]
    assert lifecycle.changes(samples) == [(0, "RUNNING", ""), (2, "SUSPENDING", ""), (4, "SUSPENDED", "")]


def test_a_changed_reason_alone_is_a_change():
    samples = [(0, "TERMINATED", ""), (1, "TERMINATED", "exit 3")]
    assert len(lifecycle.changes(samples)) == 2


def test_first_at_finds_the_first_sample_in_a_state_or_none():
    samples = [(0, "RUNNING", ""), (5.5, "SUSPENDED", ""), (9, "SUSPENDED", "")]
    assert lifecycle.first_at(samples, "SUSPENDED") == 5.5
    assert lifecycle.first_at(samples, "TERMINATED") is None


def test_poll_stops_at_the_wanted_state_and_returns_every_sample():
    client = FakeClient(["PENDING", "PENDING", "RUNNING"])
    samples = lifecycle.poll(client, "vm", lambda s: s == "RUNNING", timeout=30, interval=0)
    assert [s[1] for s in samples] == ["PENDING", "PENDING", "RUNNING"]


def test_poll_gives_up_at_the_timeout():
    client = FakeClient(["RUNNING"])
    samples = lifecycle.poll(client, "vm", lambda s: False, timeout=0.05, interval=0.01)
    assert samples[-1][1] == "RUNNING" and len(samples) >= 2


def test_poll_reports_why_a_vm_ended():
    client = FakeClient(["RUNNING", "TERMINATED"])
    samples = lifecycle.poll(client, "vm", lambda s: s == "TERMINATED", timeout=30, interval=0)
    assert samples[-1] == (samples[-1][0], "TERMINATED", "boom")


def test_the_managed_ingress_connector_arn_names_the_region():
    assert lifecycle.http_ingress("us-west-2") == "arn:aws:lambda:us-west-2:aws:network-connector:aws-network-connector:HTTP_INGRESS"
