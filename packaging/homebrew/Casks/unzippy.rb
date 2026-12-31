cask "unzippy" do
  version "0.6.0"
  sha256 "c76d4adcadf77302d27a24c546c6c90031aa4fca3ae96aab930d060295ab132b"

  url "https://github.com/feffelicious/unzippy/releases/download/v#{version}/Unzippy-v#{version}-universal.dmg"
  name "Unzippy"
  desc "Ultra-fast, safe, multi-threaded .zip extractor"
  homepage "https://github.com/feffelicious/unzippy"

  depends_on macos: ">= :monterey"

  app "Unzippy.app"
  binary "#{appdir}/Unzippy.app/Contents/MacOS/unzippy-cli", target: "unzippy"

  postflight do
    system_command "/usr/bin/xattr", args: ["-cr", "#{appdir}/Unzippy.app"]
  end

  zap trash: [
    "~/Library/Preferences/com.feffelicious.unzippy.plist",
    "~/Library/Saved Application State/com.feffelicious.unzippy.savedState",
  ]
end
