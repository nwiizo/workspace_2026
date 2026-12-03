# syntax=docker/dockerfile:1
# One image with every bookstore service and the load generator.
# Build from the workspace root:
#   docker build -f crates/bookstore/Dockerfile -t bookstore:dev .
FROM rust:1.100-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p bookstore -p loadgen \
 && mkdir -p /out \
 && for bin in storefront catalog inventory accounts orders order-processor externals delay-link loadgen; do \
      cp "target/release/$bin" /out/; \
    done

FROM debian:bookworm-slim
COPY --from=build /out/ /usr/local/bin/
USER 65532:65532
