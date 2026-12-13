# Security policy

## Reporting a vulnerability

Report a vulnerability privately. Do not open a public issue or pull request for it.

On the [repository page](https://github.com/bnusunny/lambox), choose **Security**, then **Report a vulnerability**. This opens a private advisory that only the maintainers can read. Include the version (`lbx --version`), what you did, and what happened.

You can expect an acknowledgement within 5 working days. After that the maintainers will tell you whether they accept the report and keep you updated until a fix is released. This is a small project without a guaranteed fix time.

## Supported versions

Fixes go into the latest release. While the project is at 0.x that means the latest 0.minor.patch: upgrade to it. Version 0.0.1 (published as `lmv`) is not supported.

## Scope

The `lbx` CLI, the `lambox` SDKs for Rust, Python and Node.js, and `lambox-init`, the daemon in the guest. [Access and security](https://bnusunny.github.io/lambox/concepts/security.html) describes the trust model. Problems in AWS Lambda MicroVMs itself belong with AWS: see <https://aws.amazon.com/security/vulnerability-reporting/>.
