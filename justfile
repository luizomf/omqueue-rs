# omq tasks. Run `just check` before every commit.

# format, lint and every test
check:
    cargo fmt --check
    cargo clippy --all-targets --locked -- -D warnings
    cargo test --locked

# the same check on Linux, in a container (needs Docker); each checkout has its
# own target volume, or Cargo would take one's build for the other's
check-linux:
    docker run --rm --init --tmpfs /state:size=300m -v "$PWD:/src:ro" -v omq-cargo:/usr/local/cargo/registry -v "omq-target-$(basename "$PWD"):/target" \
      -e CARGO_TARGET_DIR=/target -w /src rust:1.100.1-alpine \
      sh -c 'apk add -q --no-cache musl-dev perl tzdata && rustup -q component add clippy rustfmt && \
        cargo clippy --all-targets --locked -- -D warnings && cargo test --locked && \
        cargo build --locked && export OMQ=/target/debug/omq && \
        { sh tests/unkillable.sh & unkillable=$!; sh tests/full-disk.sh && wait $unkillable; }'

# a static Linux binary for this machine's architecture, into dist/
build-linux:
    mkdir -p dist
    docker run --rm -v "$PWD:/src:ro" -v "$PWD/dist:/dist" -v omq-cargo:/usr/local/cargo/registry -v "omq-target-$(basename "$PWD"):/target" \
      -e CARGO_TARGET_DIR=/target -w /src rust:1.100.1-alpine \
      sh -c 'apk add -q --no-cache musl-dev && cargo build --release --locked && install -m 755 /target/release/omq /dist/omq-linux-$(uname -m)'

# format the code
fmt:
    cargo fmt

# record the README's demo in a container (needs Docker)
demo:
    img=$(docker build -q -f demo/Dockerfile .) && docker run --rm --network none "$img" > demo/demo.gif.new && mv demo/demo.gif.new demo/demo.gif
