# syntax=docker/dockerfile:1
FROM python:3.12-slim-bookworm
WORKDIR /test
RUN pip install --no-cache-dir grpcio-tools==1.78.0 solders==0.26.0
ADD --checksum=sha256:80ee337f361198a0722cb5bdf244fe41838949ab7a3af6d1b182b7fdca9abf02 https://github.com/rpcpool/yellowstone-grpc/releases/download/v16.1.5%2Bsolana.4.3.2/geyser.proto /test/geyser.proto
ADD --checksum=sha256:e5d16ba9a9e83f6ed8c92a96b6b75dfd64c43f897b976011eb3ec5abe2f3c818 https://github.com/rpcpool/yellowstone-grpc/releases/download/v16.1.5%2Bsolana.4.3.2/solana-storage.proto /test/solana-storage.proto
RUN python -m grpc_tools.protoc -I. --python_out=. --grpc_python_out=. solana-storage.proto geyser.proto
COPY smoke.py .
ENTRYPOINT ["python", "smoke.py"]
