FROM rust:latest AS runner
WORKDIR /app

# Optional: speed + dependencies
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates pkg-config libssl-dev \
  && rm -rf /var/lib/apt/lists/*

# Copy only manifest first (cache deps)
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo "fn main() {}" > src/main.rs
RUN cargo build --release || true

# Now copy the real source
COPY . .

# The commit this image was built from.
#
# `.dockerignore` excludes `.git/`, so the build script inside the image has
# no repository to ask and would record `unknown`. Passing it in keeps
# `GET /version` able to name a commit, which is the only way to verify from
# outside that a running container is serving the code you think it is.
#
#   docker build --build-arg HIKMALAYER_BUILD_COMMIT=$(git rev-parse HEAD) .
#
# Unset, the image still builds and reports `unknown` rather than inventing
# a value.
ARG HIKMALAYER_BUILD_COMMIT=""
ENV HIKMALAYER_BUILD_COMMIT=${HIKMALAYER_BUILD_COMMIT}

# Build real binary (optional; compose can run cargo run too)
RUN cargo build --release

EXPOSE 3000
CMD ["./target/release/hikmalayer"]
