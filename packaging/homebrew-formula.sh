#!/usr/bin/env bash
# Prints the Homebrew formula for a release, from the .sha256 files the release workflow
# builds. The release workflow pushes it to sezginacer/homebrew-tap as Formula/chokepoint.rb.
#
#   packaging/homebrew-formula.sh 0.4.0 dist > chokepoint.rb
set -euo pipefail
version=$1 dist=$2
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "bad version: $version" >&2; exit 1; }
base="https://github.com/sezginacer/chokepoint/releases/download/v$version"

asset() { # url and sha256 lines for one target
  local file="chokepoint-v$version-$1.tar.gz" sum
  sum=$(cut -d' ' -f1 "$dist/$file.sha256")
  [[ $sum =~ ^[0-9a-f]{64}$ ]] || { echo "bad checksum for $file" >&2; exit 1; }
  printf '      url "%s/%s"\n      sha256 "%s"\n' "$base" "$file" "$sum"
}

cat <<EOF
class Chokepoint < Formula
  desc "Simulated external service for load testing a dependency bottleneck"
  homepage "https://github.com/sezginacer/chokepoint"
  license "MIT"

  on_macos do
    on_arm do
$(asset aarch64-apple-darwin)
    end
    on_intel do
$(asset x86_64-apple-darwin)
    end
  end

  on_linux do
    on_arm do
$(asset aarch64-unknown-linux-musl)
    end
    on_intel do
$(asset x86_64-unknown-linux-musl)
    end
  end

  def install
    bin.install "chokepoint"
    # The example config, sample specs and k6 scenario, under \$(brew --prefix)/share/chokepoint.
    pkgshare.install "config.yaml", "examples", "k6"
  end

  test do
    assert_match "simulates an external service", shell_output("#{bin}/chokepoint --help")
    (testpath/"api.yaml").write <<~YAML
      openapi: 3.0.0
      info: { title: Test, version: "1" }
      paths:
        /ping:
          get:
            responses:
              "200": { description: ok }
    YAML
    assert_match "/ping", shell_output("#{bin}/chokepoint import api.yaml")
  end
end
EOF
