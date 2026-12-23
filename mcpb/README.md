# MCP bundle

`logscan-mcp.mcpb` is a zip file with the `logscan-mcp` builds for every platform, in the
[MCPB format](https://github.com/modelcontextprotocol/mcpb). The [Claude Code plugin](../plugins/logscan)
downloads it from a GitHub release, so users don't need Rust.

- `manifest.json` tells the client how to start the server. `pack.sh` fills in the version from
  `Cargo.toml`.
- `launch.sh` picks the build for the machine on macOS and Linux.
- `pack.sh <builds> <output.mcpb>` makes the bundle. It lists the files it expects.

## When you release

Raise the version in one pull request, in all of these places. Its checks fail if they don't match.

- `Cargo.toml`: `workspace.package.version` and the `logscan-core` dependency. Then run
  `cargo update --workspace`, which updates `Cargo.lock`.
- [`server.json`](../logscan-mcp/server.json): both versions.
- [`plugin.json`](../plugins/logscan/.claude-plugin/plugin.json): `version`, and the one in the
  `mcpServers` URL. The plugin names one release, so users get a server that was tested with it.

Once it is merged, the [release workflow](../.github/workflows/release.yml) builds the downloads,
publishes the crates on crates.io, creates the tag and the GitHub release, and
[updates the MCP Registry](../.github/workflows/mcp-registry.yml). New plugin installs have no tools
until it finishes, which takes about 15 minutes. If a job fails, fix the cause and choose
**Re-run failed jobs**. Crates that are already published are skipped.

### Signing in to crates.io

No token is stored. crates.io trusts the release workflow through
[trusted publishing](https://crates.io/docs/trusted-publishing), which is set up once for each crate,
under **Settings** and **Trusted Publishing**:

| Field | Value |
|---|---|
| Publisher | GitHub |
| Repository owner | `zeeshanalico` |
| Repository name | `logscan` |
| Workflow filename | `release.yml` |
| Environment name | leave empty |

A new crate must be published by hand once before it can be set up, and be added to the list in the
workflow.

Users get a plugin update only when its `version` changes, also for changes to the skill.
