# syntax=docker/dockerfile:1
# Use the Surfpool image from the same release as this Dockerfile.
ARG SURFPOOL_IMAGE=surfpool/surfpool:1.9.0
FROM ${SURFPOOL_IMAGE}
ARG TARGETARCH
# Yellowstone publishes a Linux x86_64 library. Its Agave plugin interface
# must match Surfpool's Cargo.lock. Test the pair before publishing a tag.
RUN test "$TARGETARCH" = amd64
ADD --chmod=0644 --checksum=sha256:4655c43532acc4ffc0403e9078d7c758f3e59eebd58bf05294acbb41c10d6dd1 https://github.com/rpcpool/yellowstone-grpc/releases/download/v16.1.5%2Bsolana.4.3.2/libyellowstone_grpc_geyser.so /opt/yellowstone/
COPY geyser.json /opt/yellowstone/geyser.json
EXPOSE 10000
CMD ["start", "--no-tui", "--offline", "--no-deploy", "--geyser-plugin-config", "/opt/yellowstone/geyser.json"]
