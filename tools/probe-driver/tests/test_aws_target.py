"""AwsTarget against a stand-in client. These tests check our own call shapes and refresh
logic only. They say nothing about the real service."""

from lambox_probe_driver.target import AwsTarget


class FakeClient:
    def __init__(self):
        self.tokens_minted = 0
        self.last_token_call = None

    def get_microvm(self, microvmIdentifier):
        assert microvmIdentifier == "mvm-1"
        return {"endpoint": "abc.example.test"}

    def create_microvm_auth_token(self, **kwargs):
        self.tokens_minted += 1
        self.last_token_call = kwargs
        return {"authToken": {"X-aws-proxy-auth": f"token-{self.tokens_minted}"}}


class Clock:
    def __init__(self):
        self.t = 1000.0

    def __call__(self):
        return self.t


def make(minutes=30):
    client, clock = FakeClient(), Clock()
    return AwsTarget(client, "mvm-1", 9100, token_minutes=minutes, now=clock), client, clock


def test_url_and_headers_come_from_the_microvm_and_a_port_scoped_token():
    target, client, _ = make()
    assert target.base_url == "https://abc.example.test"
    assert target.ws_url("/ws/echo") == "wss://abc.example.test/ws/echo"
    assert target.headers() == {"X-aws-proxy-auth": "token-1", "X-aws-proxy-port": "9100"}
    assert client.last_token_call == {
        "microvmIdentifier": "mvm-1", "expirationInMinutes": 30, "allowedPorts": [{"port": 9100}],
    }


def test_the_token_is_reused_until_shortly_before_it_expires():
    target, client, clock = make(minutes=30)
    target.headers()
    clock.t += 30 * 60 - 301
    target.headers()
    assert client.tokens_minted == 1
    clock.t += 2
    assert target.headers()["X-aws-proxy-auth"] == "token-2"
    assert client.tokens_minted == 2


def test_websocket_subprotocols_carry_the_token_and_the_port():
    target, _, _ = make()
    assert target.ws_subprotocols() == [
        "lambda-microvms.authentication.token-1", "lambda-microvms", "lambda-microvms.port.9100",
    ]


def test_exposure_variants_use_the_credentials_each_one_names():
    target, client, _ = make()
    assert target.expected_exposure() == {"hook": True, "all": True, "mismatch": False, "badtoken": False, "none": False}

    all_ports = target.variant("all")
    assert client.last_token_call["allowedPorts"] == [{"allPorts": {}}]
    assert all_ports.headers()["X-aws-proxy-port"] == "9100"

    mismatch = target.variant("mismatch")
    assert client.last_token_call["allowedPorts"] == [{"port": 9101}]
    assert mismatch.headers()["X-aws-proxy-port"] == "9100"

    assert target.variant("badtoken").headers()["X-aws-proxy-auth"] == "not-a-valid-token"
    assert "X-aws-proxy-auth" not in target.variant("none").headers()
    assert target.variant("nonsense") is None
