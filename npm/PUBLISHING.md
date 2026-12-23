# Publishing logscan-mcp on npm

The [release workflow](../.github/workflows/release.yml) packs the server as `logscan-mcp-<version>.tgz`,
tries it with `npx` on Windows, macOS and Linux, and adds it to the GitHub release. It doesn't publish to
npm.

## The first time

You need [Node.js](https://nodejs.org), which includes `npm`. On Windows, use Command Prompt.

1. [Create an npm account](https://www.npmjs.com/signup) and confirm your email address.
2. Turn on two-factor authentication in your npm account settings. npm needs it for publishing.
3. Download `logscan-mcp-<version>.tgz` from the
   [latest release](https://github.com/zeeshanalico/logscan/releases/latest).
4. Open a terminal in the download folder and run these commands, with the real version:

   ```bash
   npm login
   npm publish ./logscan-mcp-0.5.0.tgz
   ```

   Both open the browser to confirm that it's you.
5. Check that it is there. This prints the version you published:

   ```bash
   npm view logscan-mcp version
   ```

A published version can't be changed or used again, so publish only files from a release.

## After that

- **Let GitHub publish:** set up [trusted publishing](https://docs.npmjs.com/trusted-publishers) for the
  package on npmjs.com, with this repository and `release.yml`. Then the workflow can get a job that
  publishes each release without a password or token.
- **Switch the plugin:** only then change `mcpServers` in
  [`plugin.json`](../plugins/logscan/.claude-plugin/plugin.json) to start
  `npx -y logscan-mcp@<exact version>`. Before the package exists, new installs would have no tools.
  From then on, plugin users need Node.js.
