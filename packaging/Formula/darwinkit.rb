# Homebrew Formula for DarwinKit (Linux x86_64 tap: `ios-linux/tap`)
class Darwinkit < Formula
  desc "Build, test, sign, package, notarize, and run iOS & macOS apps on Linux without macOS hardware"
  homepage "https://github.com/ios-linux/darwinkit"
  version "1.2.6"
  license "GPL-3.0-or-later"

  on_linux do
    on_intel do
      url "https://github.com/ios-linux/darwinkit/releases/download/v1.2.6/darwinkit-1.2.6-x86_64.AppImage"
      sha256 "51436637dd8a847eedb2cfaa566b9da6fa26f3648dd79321f8affd10b47c3523"
    end
  end

  def install
    appimage = "darwinkit-#{version}-x86_64.AppImage"
    libexec.install appimage
    chmod 0755, libexec/appimage

    (bin/"darwinkit").write <<~EOS
      #!/bin/bash
      export APPIMAGE_EXTRACT_AND_RUN="${APPIMAGE_EXTRACT_AND_RUN:-1}"
      exec "#{libexec/appimage}" "$@"
    EOS
    chmod 0755, bin/"darwinkit"

    %w[x86sim xtool actool].each do |tool|
      (bin/tool).write <<~EOS
        #!/bin/bash
        export APPIMAGE_EXTRACT_AND_RUN="${APPIMAGE_EXTRACT_AND_RUN:-1}"
        exec "#{libexec/appimage}" "#{tool}" "$@"
      EOS
      chmod 0755, bin/tool
    end
  end

  def caveats
    <<~EOS
      DarwinKit ships as a self-contained AppImage wrapped with APPIMAGE_EXTRACT_AND_RUN=1.
      Verify installation and host readiness with:
        darwinkit --version
        x86sim check
      Report issues at:
        https://github.com/ios-linux/darwinkit/issues
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/darwinkit --version")
  end
end
