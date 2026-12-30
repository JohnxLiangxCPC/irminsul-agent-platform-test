# Stage only the locked Linux build for the requested service.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS api
ARG VERSION
LABEL org.opencontainers.image.version=$VERSION
COPY --chmod=0555 api /usr/local/bin/api
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/api"]
