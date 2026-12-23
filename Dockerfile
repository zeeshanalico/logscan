# Runs the logscan-mcp server over stdio. MCP directories build this file to inspect the server.
# The container only sees what you mount, so mount your logs read-only at the same path:
#   docker run -i --rm -v /var/log:/var/log:ro logscan-mcp
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p logscan-mcp

FROM debian:bookworm-slim
COPY --from=build /src/target/release/logscan-mcp /usr/local/bin/logscan-mcp
ENTRYPOINT ["logscan-mcp"]
