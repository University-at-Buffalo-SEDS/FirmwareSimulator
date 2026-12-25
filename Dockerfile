FROM rust:bookworm AS groundstation
RUN apt-get update \
    && apt-get install -y --no-install-recommends git libudev-dev pkg-config cmake \
    && rm -rf /var/lib/apt/lists/*
ARG GROUNDSTATION_REPOSITORY=https://github.com/University-at-Buffalo-SEDS/GroundStation26.git
# Pinned so a rebuild never reuses a cached GroundStation layer built from an
# older dev: a floating "dev" ref leaves this RUN line unchanged, Docker reuses
# the stale layer, and its backend rejects every frame of a newer SEDSnet wire
# format (recv_packet InvalidType). Bump both pins together with the boards'
# SEDSnet (main) and GroundStation26 dev.
ARG GROUNDSTATION_REF=d571f0c8cca086c7fe781072966d7c7dbd8110ce
ARG GROUNDSTATION_SEDSNET_RELEASE=10.0.1
ARG GROUNDSTATION_SEDSNET_GIT_REV=
RUN git init /groundstation \
    && git -C /groundstation remote add origin "${GROUNDSTATION_REPOSITORY}" \
    && git -C /groundstation fetch --depth 1 origin "${GROUNDSTATION_REF}" \
    && git -C /groundstation checkout --detach FETCH_HEAD \
    && git -C /groundstation submodule update --init --recursive \
    && if [ -n "${GROUNDSTATION_SEDSNET_GIT_REV}" ]; then \
         cargo add --manifest-path /groundstation/backend/Cargo.toml \
           SEDSnet --git https://github.com/Rylan-Meilutis/SEDSnet.git \
           --rev "${GROUNDSTATION_SEDSNET_GIT_REV}"; \
       elif [ -n "${GROUNDSTATION_SEDSNET_RELEASE}" ]; then \
         cargo update --manifest-path /groundstation/Cargo.toml \
           -p SEDSnet --precise "${GROUNDSTATION_SEDSNET_RELEASE}"; \
       else \
         cargo update --manifest-path /groundstation/Cargo.toml -p SEDSnet; \
       fi \
    && cargo tree --locked --manifest-path /groundstation/Cargo.toml -p SEDSnet --depth 0 > /groundstation/sedsnet-source-proof.txt \
    && if grep -q '^hitl_mode *=' /groundstation/backend/Cargo.toml; then \
         cargo build --locked --manifest-path /groundstation/Cargo.toml \
           -p groundstation_backend --release --features hitl_mode; \
       else \
         cargo build --locked --manifest-path /groundstation/Cargo.toml \
           -p groundstation_backend --release --features firmware_sim; \
       fi

FROM mcr.microsoft.com/dotnet/sdk:8.0 AS uart-tests
RUN apt-get update && apt-get install -y --no-install-recommends dosfstools mtools && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY renode/peripherals/SedsStm32Uart.cs renode/peripherals/SedsStm32Uart.cs
COPY tests/uart-concurrency tests/uart-concurrency
RUN dotnet publish tests/uart-concurrency/UartConcurrency.csproj -c Release -o /uart-check
RUN dotnet /uart-check/UartConcurrency.dll
COPY renode/peripherals/SedsLtc2990.cs renode/peripherals/SedsLtc2990.cs
COPY tests/ltc2990 tests/ltc2990
RUN dotnet publish tests/ltc2990/Ltc2990.csproj -c Release -o /ltc-check
RUN dotnet /ltc-check/Ltc2990.dll
COPY renode/peripherals/SedsStm32Sdmmc.cs renode/peripherals/SedsStm32Sdmmc.cs
COPY tests/sdmmc tests/sdmmc
RUN dotnet run --project tests/sdmmc/Sdmmc.csproj -c Release
COPY renode/peripherals/SedsStm32Dma.cs renode/peripherals/SedsStm32Dma.cs
COPY tests/adc-dma tests/adc-dma
RUN dotnet run --project tests/adc-dma/AdcDma.csproj -c Release

COPY tests/uart-dma-lock-order tests/uart-dma-lock-order
RUN dotnet run --project tests/uart-dma-lock-order/UartDmaLockOrder.csproj -c Release -- 200000

COPY renode/peripherals/SedsStm32Adc.cs renode/peripherals/SedsStm32Adc.cs
COPY tests/adc-registers tests/adc-registers
RUN dotnet run --project tests/adc-registers/AdcRegisters.csproj -c Release

COPY renode/peripherals/SedsRadioMedium.cs renode/peripherals/SedsRadioMedium.cs
COPY tests/radio-medium tests/radio-medium
RUN dotnet publish tests/radio-medium/RadioMedium.csproj -c Release -o /radio-check
RUN dotnet /radio-check/RadioMedium.dll

FROM rust:1.98-bookworm AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock* build.rs ./
COPY src src
COPY core core
COPY mcu mcu
COPY peripherals peripherals
COPY renode renode
COPY tests tests
COPY examples examples
RUN cargo test --locked
RUN cargo build --release --locked

FROM debian:bookworm-slim AS renode
ARG TARGETARCH
ARG RENODE_BUILD=1.16.1+20260828git00139efee
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
RUN case "$TARGETARCH" in \
      amd64) archive="renode-${RENODE_BUILD}.linux-portable.tar.gz"; checksum="03c2cd3bd457d6863157a006191ec806f1f6bd024ef5e43c62b05b959de2ed9f" ;; \
      arm64) archive="renode-${RENODE_BUILD}.linux-arm64-portable.tar.gz"; checksum="e4dd7a25a9717a685aae9bef72b76f162ae18662069c7aa9ade600eacde492cb" ;; \
      *) echo "unsupported container architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && curl -fsSL "https://builds.renode.io/${archive}" -o /tmp/renode.tar.gz \
    && echo "${checksum}  /tmp/renode.tar.gz" | sha256sum -c - \
    && mkdir -p /opt/renode \
    && tar -xzf /tmp/renode.tar.gz --strip-components=1 -C /opt/renode \
    && rm /tmp/renode.tar.gz

FROM mcr.microsoft.com/dotnet/runtime:8.0-bookworm-slim
# One image contains every bundled profile. The board layout's `mcu` and
# optional runtime descriptor select the exact silicon platform.
LABEL org.opencontainers.image.source="https://github.com/University-at-Buffalo-SEDS/FirmwareSimulator"
# The commit this image was built from and its commit time (UTC). Board
# runners reuse local tags across simulator revisions and refuse an image older
# than the simulator their layout needs. `build.py image` and the board runners
# pass both; a build without them carries empty labels and is judged by its
# creation time instead.
ARG SOURCE_REVISION=
ARG SOURCE_COMMIT_TIME=
LABEL org.opencontainers.image.revision="${SOURCE_REVISION}" \
      edu.buffalo.seds.firmware-sim.commit-time="${SOURCE_COMMIT_TIME}"
ENV SIM_ARCH=all
ENV FIRMWARE_SIM_ROOT=/opt/firmware-sim
ENV FIRMWARE_SIM_CONTAINER=1
ENV RENODE=/opt/renode/renode
# One GroundStation binary holds every station mode; the bundled backend starts
# in HITL (a backend built with the legacy hitl_mode feature ignores this).
ENV GS_STATION_MODE=hitl
USER root
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libudev1 dosfstools mtools libfaketime \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/firmware-sim /usr/local/bin/firmware-sim
COPY --from=uart-tests /uart-check /opt/firmware-sim/uart-check
COPY --from=uart-tests /radio-check /opt/firmware-sim/radio-check
COPY --from=groundstation /groundstation/target/release/groundstation_backend /usr/local/bin/groundstation_backend
COPY --from=groundstation /groundstation/sedsnet-source-proof.txt /opt/firmware-sim/groundstation-sedsnet-source.txt
COPY --from=groundstation /groundstation/backend/layout /opt/groundstation/backend/layout
COPY --from=groundstation /groundstation/backend/config /opt/groundstation/backend/config
COPY --from=groundstation /groundstation/backend/comms /opt/groundstation/backend/comms
COPY --from=renode /opt/renode /opt/renode
COPY renode /opt/firmware-sim/renode
RUN useradd --create-home --uid 10001 simulator
RUN mkdir -p /opt/groundstation/backend/data \
    && chown -R simulator:simulator /opt/groundstation \
    && ln -s /opt/groundstation /groundstation
USER simulator
ENV HOME=/home/simulator
WORKDIR /home/simulator
ENTRYPOINT ["firmware-sim"]
CMD ["--help"]
