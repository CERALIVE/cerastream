# Contributing to cerastream

Thanks for helping. cerastream is the CeraLive streaming engine, so a change here
reaches every device. This guide covers what a pull request needs.

## Build and test

Run the same gates CI runs before you open a pull request. The full list is in
[docs/agents/commands.md](docs/agents/commands.md), and platform prerequisites are
in [docs/agents/build.md](docs/agents/build.md). Before you change a subsystem, read
its contract through the [engine subsystem index](docs/agents/README.md).

## Pull requests

- Fill in the [pull request template](.github/PULL_REQUEST_TEMPLATE.md).
- Every behavior change ships with a test. Never delete, skip or weaken an existing test.
- Commits carry the human author only. Don't add AI attribution trailers.

## License of contributions

cerastream is licensed under the GNU General Public License, version 3 or (at your
option) any later version. Your contribution is accepted under that same license
(inbound = outbound). There's no CLA and no DCO sign-off.

## Security

Don't report vulnerabilities in public issues. Use GitHub private vulnerability
reporting: https://github.com/CERALIVE/cerastream/security/advisories/new

## Questions

Ask on the CeraLive Discord: https://discord.gg/Q2bvU49yx2
