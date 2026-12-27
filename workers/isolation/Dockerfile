# What agents get to see during a benchmark, besides the task: tools and packages.
# Built by `router-bench image`, which puts only these files in the context.
FROM node:24-bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git python3 ripgrep \
 && rm -rf /var/lib/apt/lists/*

# The worker with its lock file, without the agents that are not supported here.
COPY worker /opt/worker
RUN cd /opt/worker && npm ci --omit=dev --no-audit --no-fund \
 && rm -rf node_modules/@anthropic-ai/claude-agent-sdk-* /root/.npm

# Packages of the project, as its own lock file states them. No code of the project.
COPY project /deps
RUN cd /deps && if [ -f package-lock.json ]; then npm ci --ignore-scripts --no-audit --no-fund; fi \
 && rm -rf package.json package-lock.json /root/.npm

RUN mkdir -p /work /state && chmod 1777 /work /state
WORKDIR /work
