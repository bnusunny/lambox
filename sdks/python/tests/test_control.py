"""`Microvms` against a stub boto3 client that answers the calls it gets."""

import asyncio

import pytest

from lambda_microvms import Microvms
from lambda_microvms.aio import AsyncMicrovms
from lambda_microvms.errors import InvalidError

ARN = "arn:aws:lambda:us-west-2:1:microvm-image:"


class _Meta:
    region_name = "us-west-2"


class StubClient:
    meta = _Meta()

    def __init__(self):
        self.calls = []

    def list_microvm_images(self, **kw):
        self.calls.append(("list_microvm_images", kw))
        if "nextToken" not in kw:
            # A deleted image keeps its name in the list for a while.
            return {"items": [{"name": "img", "imageArn": ARN + "old", "state": "DELETED"}], "nextToken": "p2"}
        return {"items": [{"name": "img", "imageArn": ARN + "new", "state": "UPDATED"}]}

    def list_microvm_image_versions(self, **kw):
        self.calls.append(("list_microvm_image_versions", kw))
        return {"items": [{"imageVersion": "10.0"}, {"imageVersion": "2.0"}, {"imageVersion": "9.0"}]}

    def run_microvm(self, **kw):
        self.calls.append(("run_microvm", kw))
        return {"microvmId": "microvm-1", "endpoint": "vm.example"}


def test_a_deleted_image_with_the_same_name_is_skipped():
    vms = Microvms(StubClient())
    assert vms.image_arn("img") == ARN + "new"


def test_a_missing_image_is_an_error():
    vms = Microvms(StubClient())
    with pytest.raises(InvalidError, match="no MicroVM image named 'other'"):
        vms.image_arn("other")


def test_versions_sort_by_number_and_n_means_n_0():
    vms = Microvms(StubClient())
    assert vms.image_versions("img") == ["2.0", "9.0", "10.0"]
    assert vms.resolve_image_version("img", "10") == "10.0"
    assert vms.resolve_image_version("img", "2.0") == "2.0"
    with pytest.raises(InvalidError, match="has no version '3'; it has 2.0, 9.0, 10.0"):
        vms.resolve_image_version("img", "3")


def test_run_passes_the_resolved_version_and_omits_it_by_default():
    client = StubClient()
    vms = Microvms(client)
    vms.run("img", wait=False)
    assert "imageVersion" not in client.calls[-1][1]
    started = vms.run("img", image_version="9", execution_role="arn:aws:iam::1:role/r", wait=False)
    name, kw = client.calls[-1]
    assert name == "run_microvm"
    assert kw["imageIdentifier"] == ARN + "new" == started.image_arn
    assert kw["imageVersion"] == "9.0"
    assert kw["executionRoleArn"] == "arn:aws:iam::1:role/r"


def test_run_refuses_a_version_the_image_lacks_before_starting_anything():
    client = StubClient()
    with pytest.raises(InvalidError, match="no version '4'"):
        Microvms(client).run("img", image_version="4", wait=False)
    assert all(name != "run_microvm" for name, _ in client.calls)


def test_the_asyncio_api_passes_the_version_through():
    client = StubClient()
    vms = AsyncMicrovms(client)
    asyncio.run(vms.run("img", image_version="2", wait=False))
    assert client.calls[-1][1]["imageVersion"] == "2.0"
