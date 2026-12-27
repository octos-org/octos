class Octos < Formula
  desc "AI agent harness: octos chat and octos serve in one binary"
  homepage "https://github.com/octos-org/octos"
  version "2.0.3"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/octos-org/octos/releases/download/v2.0.3/octos-bundle-aarch64-apple-darwin.tar.gz"
      sha256 "4fdefe4345fe6fa3079577206be58c3615ce997427e79d3ca9f6885eebbbac31"
    end
    on_intel do
      odie "octos requires Apple Silicon; no x86_64 macOS build is published"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/octos-org/octos/releases/download/v2.0.3/octos-bundle-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "89a361b16a41cffeb060363b65244e1c12543c0525e7ae7d1f09af9987d212cf"
    end
    on_arm do
      url "https://github.com/octos-org/octos/releases/download/v2.0.3/octos-bundle-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "0c1891bdc8c5c09fc5eb3c1e8479f7837be6c50cb32d8cb9bddb3315f786d411"
    end
  end

  def install
    bin.install "octos"
  end

  test do
    assert_match "octos", shell_output("#{bin}/octos --version")
  end
end
