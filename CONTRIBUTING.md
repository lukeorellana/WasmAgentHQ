# Contributing

Contributions are welcome. Discuss substantial changes with maintainers before
starting, then open a focused pull request describing the behavior, limitations,
and relevant evidence. Do not include credentials, private data, or deployment
identifiers. Changes to live systems and disruptive conformance tests require a
separate operational decision.

## Certification and license

By adding a `Signed-off-by: Name <email>` trailer, you certify your contribution
under the [Developer Certificate of Origin 1.1](https://developercertificate.org/).
Unless explicitly agreed otherwise, contributions are submitted under the
[Apache License 2.0](LICENSE). Only submit work you have the right to contribute.

## Local checks

Run the relevant tests and formatting checks for the files changed. Infrastructure
checks use `python3 -B -m unittest discover -s infra/tests -p 'test_*.py'`;
install the pinned dependencies in `infra/requirements.txt` first. Rust and
TypeScript checks and their prerequisites are listed in
[infrastructure validation](.github/workflows/validate-infra.yml). Cluster tests
are not a prerequisite for an ordinary documentation contribution.

## Community conduct

Be respectful, constructive, and inclusive. Harassment, discrimination, and
disclosure of others' private information are not acceptable. Report conduct
concerns privately to the maintainers.
