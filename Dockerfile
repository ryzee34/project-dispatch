# Official images through the public ECR mirror: Docker Hub's anonymous
# pull limits and token errors were failing CI builds.
FROM public.ecr.aws/docker/library/rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin dispatchd && cp target/release/dispatchd /dispatchd

FROM public.ecr.aws/docker/library/debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /dispatchd /usr/local/bin/dispatchd
USER nobody
ENV LOG_FORMAT=json RUST_LOG=info
EXPOSE 8080
CMD ["dispatchd", "serve"]
