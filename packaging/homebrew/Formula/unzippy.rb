class Unzippy < Formula
  desc "Ultra-fast, safe, multi-threaded .zip extractor"
  homepage "https://github.com/feffelicious/unzippy"
  version "0.6.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/feffelicious/unzippy/releases/download/v#{version}/unzippy-v#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "685d2ce8ce60f78281fe58e3823a1475396580e0b25c7d23a6831e127d8bc4fa"
    end
    on_intel do
      url "https://github.com/feffelicious/unzippy/releases/download/v#{version}/unzippy-v#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "9cd4c1670897217640b8fa3400d5c94cb9756116f2e00960b815f137be80035d"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/feffelicious/unzippy/releases/download/v#{version}/unzippy-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "85ec522266c8dd1aa02e8ffcb51e08f0974e94b12667dd8720f137a6b28b7eb7"
    end
  end

  def install
    bin.install "unzippy"
  end

  test do
    assert_match "unzippy #{version}", shell_output("#{bin}/unzippy --version")
  end
end
