// This is set automatically when running in Github Actions
variable "CI" { default = "false" }
// Git version information
variable "GIT_COMMIT_HASH" { default = "unknown" }
variable "GIT_VERSION" { default = "unknown" }
variable "GIT_SHORT_HASH" { default = "unknown" }
// sccache S3 config — empty bucket disables sccache entirely (plain rustc under BuildKit cache mounts)
variable "SCCACHE_BUCKET"        { default = "" }
variable "SCCACHE_REGION"        { default = "us-east-1" }
variable "SCCACHE_S3_KEY_PREFIX" { default = "sccache/docker/arc-node" }

variable "IMAGES" {
  default = [
    { name = "execution" },
    { name = "consensus" },
    { name = "engine-bench" },
  ]
}

group "default" {
  targets = [for image in IMAGES : "arc-${image.name}"]
}

target "docker-metadata-action" {}

target "meta-target" {
  matrix = { item = IMAGES }

  name      = "${item.name}-meta-target"
  platforms = CI ? ["linux/amd64", "linux/arm64"] : []
  output    = CI ? [] : ["type=docker"]
  tags = [
    # Will be overridden in CI
    "arc/${item.name}:latest",
  ]

  context    = "."
  dockerfile = "deployments/Dockerfile.${item.name}"
  target     = "release-runtime"

  contexts = {
    certs = "./deployments/certs"
  }

  # Lets the cargo-chef cook/build stages authenticate clones of private git
  # dependencies (e.g. crcl-main/circle-chain-consensus). Sourced from the
  # GITHUB_TOKEN env var the build workflow exports via pre_build_command.
  secret = [
    "id=github_token,env=GITHUB_TOKEN",
    "id=aws_access_key_id,env=AWS_ACCESS_KEY_ID",
    "id=aws_secret_access_key,env=AWS_SECRET_ACCESS_KEY",
    "id=aws_session_token,env=AWS_SESSION_TOKEN",
  ]

  args = {
    GIT_COMMIT_HASH       = GIT_COMMIT_HASH
    GIT_VERSION           = GIT_VERSION
    GIT_SHORT_HASH        = GIT_SHORT_HASH
    SCCACHE_BUCKET        = SCCACHE_BUCKET
    SCCACHE_REGION        = SCCACHE_REGION
    SCCACHE_S3_KEY_PREFIX = SCCACHE_S3_KEY_PREFIX
  }
}

target "target" {
  matrix = { item = IMAGES }

  name     = "arc-${item.name}"
  inherits = ["${item.name}-meta-target", "docker-metadata-action"]
}

target "dev-meta-target" {
  matrix = { item = IMAGES }

  name     = "${item.name}-dev-meta-target"
  inherits = ["${item.name}-meta-target"]
  target   = "dev-runtime"
  tags = [
    "arc/${item.name}-dev:latest",
  ]
}

target "dev-target" {
  matrix = { item = IMAGES }

  name     = "arc-${item.name}-dev"
  inherits = ["${item.name}-dev-meta-target", "docker-metadata-action"]
}

// Extracts sccache JSON stats from the builder stage for Datadog metrics submission.
// Run with --output type=local,dest=<dir> to write sccache-stats.json files per image.
target "sccache-stats-target" {
  matrix = { item = IMAGES }

  name       = "arc-${item.name}-sccache-stats"
  inherits   = ["${item.name}-meta-target"]
  target     = "sccache-stats"
  output     = ["type=local,dest=/tmp/sccache-stats/${item.name}"]
  // No push — this target only exports metrics, never produces a registry image.
  tags       = []
}
