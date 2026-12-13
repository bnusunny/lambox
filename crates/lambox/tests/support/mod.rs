//! Helpers shared by the control-plane tests.
#![allow(dead_code)]

pub mod aws_stub;

use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_sdk_lambdamicrovms::config::{Credentials, SharedCredentialsProvider};
#[allow(unused_imports)]
pub use aws_stub::{Req, Resp, Stub};
use lambox::Microvms;
use serde_json::{Value, json};

/// An AWS configuration for the stub: fixed fake credentials, a fixed region.
pub fn config(stub: &Stub) -> SdkConfig {
    SdkConfig::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-west-2"))
        .endpoint_url(stub.url.clone())
        .credentials_provider(SharedCredentialsProvider::new(Credentials::new(
            "AKIDEXAMPLE",
            "fake-secret",
            None,
            None,
            "test",
        )))
        .build()
}

pub fn microvms(stub: &Stub) -> Microvms {
    Microvms::from_config(config(stub)).unwrap()
}

pub const REGION_ARN: &str = "arn:aws:lambda:us-west-2:123456789012";

pub fn image_arn(name: &str) -> String {
    format!("{REGION_ARN}:microvm-image:{name}")
}

/// A `GetMicrovm` answer.
pub fn vm(id: &str, state: &str, endpoint: &str) -> Value {
    json!({
        "microvmId": id,
        "state": state,
        "endpoint": endpoint,
        "imageArn": image_arn("demo"),
        "imageVersion": "1.0",
        "executionRoleArn": "arn:aws:iam::123456789012:role/exec",
        "maximumDurationInSeconds": 3600,
        "startedAt": 1_700_000_000,
        "stateReason": null,
    })
}

/// An image, as `GetMicrovmImage` and the list items carry it.
pub fn image(name: &str, state: &str) -> Value {
    json!({
        "imageArn": image_arn(name),
        "name": name,
        "state": state,
        "latestActiveImageVersion": "1.0",
        "createdAt": 1_700_000_000,
    })
}
