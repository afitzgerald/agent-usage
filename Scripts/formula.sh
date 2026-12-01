#!/usr/bin/env bash
# Prints the Homebrew formula for one release. Release runs it to publish the
# tap; run it by hand to test a formula before release.
#
# Usage: Scripts/formula.sh <tag> <macOS zip sha256> <linux x86_64 sha256> <linux aarch64 sha256>
# BASE_URL overrides where the archives are downloaded from (for local tests).
#
# `brew services start agent-usage` loads the `service do` block: a launchd job
# on macOS, a systemd user timer on Linux. Both run every minute, like the
# plist `make install` writes and the units in Resources/systemd.
set -euo pipefail

if [ "$#" -ne 4 ]; then
  echo "usage: $0 <tag> <mac sha256> <linux x86_64 sha256> <linux aarch64 sha256>" >&2
  exit 2
fi
tag=$1
mac_sha=$2
linux_x86_sha=$3
linux_arm_sha=$4
if ! [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "invalid tag: $tag (want vX.Y.Z)" >&2
  exit 2
fi
base=${BASE_URL:-https://github.com/afitzgerald/agent-usage/releases/download/$tag}

cat <<EOF
class AgentUsage < Formula
  desc "Tracks Claude Code usage and writes it to a file any app can read"
  homepage "https://github.com/afitzgerald/agent-usage"
  version "${tag#v}"
  license "MIT"

  # The macOS zip is one universal binary; brew wants the url per CPU.
  on_macos do
    depends_on macos: :sonoma
    on_intel do
      url "$base/agent-usage-$tag.zip"
      sha256 "$mac_sha"
    end
    on_arm do
      url "$base/agent-usage-$tag.zip"
      sha256 "$mac_sha"
    end
  end

  on_linux do
    on_intel do
      url "$base/agent-usage-$tag-linux-x86_64.tar.gz"
      sha256 "$linux_x86_sha"
    end
    on_arm do
      url "$base/agent-usage-$tag-linux-aarch64.tar.gz"
      sha256 "$linux_arm_sha"
    end
  end

  def install
    bin.install "agent-usage"
  end

  service do
    run [opt_bin/"agent-usage", "refresh"]
    run_type :interval
    # systemd timers default to one-minute accuracy, and brew can't change it.
    # A 60s interval elapses just after each coalesced wake-up and waits for
    # the next, so runs drift to every two minutes. 30s lands on every one.
    interval OS.mac? ? 60 : 30
    process_type :background
    # Linux leaves output to the journal: journalctl --user -u sh.brew.agent-usage
    if OS.mac?
      log_path "#{Dir.home}/Library/Logs/agent-usage.log"
      error_log_path "#{Dir.home}/Library/Logs/agent-usage.log"
    end
  end

  test do
    assert_match "selftest: ok", shell_output("#{bin}/agent-usage --selftest")
  end
end
EOF
