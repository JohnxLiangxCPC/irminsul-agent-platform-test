# Separate targets use a single, stripped binary per build context.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS base
ARG VERSION
LABEL org.opencontainers.image.version=$VERSION
USER 65532:65532

FROM base AS api
COPY --chmod=0555 api /usr/local/bin/api
ENTRYPOINT ["/usr/local/bin/api"]

FROM base AS publisher
COPY --chmod=0555 publisher /usr/local/bin/publisher
ENTRYPOINT ["/usr/local/bin/publisher"]

FROM base AS agent-runtime
COPY --chmod=0555 agent-runtime /usr/local/bin/agent-runtime
ENTRYPOINT ["/usr/local/bin/agent-runtime"]

FROM base AS workflow-runtime
COPY --chmod=0555 workflow-runtime /usr/local/bin/workflow-runtime
ENTRYPOINT ["/usr/local/bin/workflow-runtime"]

FROM base AS scheduler
COPY --chmod=0555 scheduler /usr/local/bin/scheduler
ENTRYPOINT ["/usr/local/bin/scheduler"]

FROM base AS mock-gateway
COPY --chmod=0555 mock-gateway /usr/local/bin/mock-gateway
ENTRYPOINT ["/usr/local/bin/mock-gateway"]
