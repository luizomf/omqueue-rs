# The README's demo, recorded in a container with no network: `just demo`.
FROM rust:1.100.1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM ghcr.io/charmbracelet/vhs:v2.0.1
RUN useradd --create-home --shell /bin/bash you
COPY --from=build /src/target/release/omq /usr/local/bin/omq
COPY --chown=you demo /demo
USER you
ENV USER=you LOGNAME=you
WORKDIR /home/you
ENTRYPOINT ["/demo/record.sh"]
