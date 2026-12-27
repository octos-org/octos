class Octos < Formula
  desc "AI agent harness: octos chat and octos serve in one binary"
  homepage "https://github.com/octos-org/octos"
  version "__VERSION__"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/octos-org/octos/releases/download/__TAG__/octos-bundle-aarch64-apple-darwin.tar.gz"
      sha256 "__SHA_DARWIN_ARM__"
    end
    on_intel do
      odie "octos requires Apple Silicon; no x86_64 macOS build is published"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/octos-org/octos/releases/download/__TAG__/octos-bundle-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "__SHA_LINUX_X64__"
    end
    on_arm do
      url "https://github.com/octos-org/octos/releases/download/__TAG__/octos-bundle-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "__SHA_LINUX_ARM__"
    end
  end

  def install
    bin.install "octos"
    bin.install "octos-office" if File.exist?("octos-office")
    pkgshare.install "bundled-skills" if Dir.exist?("bundled-skills")
  end

  test do
    assert_match "octos", shell_output("#{bin}/octos --version")
    assert_match "octos-office", shell_output("#{bin}/octos-office --version") if (bin/"octos-office").exist?
  end
end
