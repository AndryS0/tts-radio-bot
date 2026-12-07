# docker build -t discord-tts-bot .
# docker run -d --name tts-bot --env-file .env --restart unless-stopped discord-tts-bot
FROM rust:1.98-slim-bookworm AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential cmake \
    && rm -rf /var/lib/apt/lists/*
# Build libopus from the bundled sources and link it statically.
ENV LIBOPUS_BUNDLED=1
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/discord-tts-bot /usr/local/bin/discord-tts-bot
# glibc otherwise keeps a malloc arena per thread, which inflates memory use.
ENV MALLOC_ARENA_MAX=2
ENTRYPOINT ["/usr/local/bin/discord-tts-bot"]
