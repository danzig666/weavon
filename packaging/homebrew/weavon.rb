# The Homebrew formula for the weavon/homebrew-tap repository.
# packaging/update_manifests.py writes the version and the SHA-256 values of a release.
class Weavon < Formula
  desc "Convert documents between formats, compatible with Pandoc 3.14"
  homepage "https://weavon.org/"
  version "0.3.1-tiff.1"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    on_arm do
      url "https://github.com/danzig666/weavon/releases/download/v0.3.1-tiff.1/weavon-v0.3.1-tiff.1-aarch64-apple-darwin.tar.gz"
      sha256 "5d6cc6f3bbe3e024c7b0701d7a9565cfc43e1ccc24425782e360245b417cf53c"
    end
    on_intel do
      url "https://github.com/danzig666/weavon/releases/download/v0.3.1-tiff.1/weavon-v0.3.1-tiff.1-x86_64-apple-darwin.tar.gz"
      sha256 "d2a2fdb82de7373c88fb852e9e1b521c566afc26ff3621818acadd825eb309ec"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/danzig666/weavon/releases/download/v0.3.1-tiff.1/weavon-v0.3.1-tiff.1-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "eb35eefc93fdf4e69aeb3260c0d8de67a64de5a49249aada28ec009132350d6e"
    end
    on_intel do
      url "https://github.com/danzig666/weavon/releases/download/v0.3.1-tiff.1/weavon-v0.3.1-tiff.1-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "eeb26b78c84fe28314a13cca7cd062ef55b8cc32729ee0a961cc9bf8d7644cc2"
    end
  end

  def install
    bin.install "weavon"
    generate_completions_from_executable(bin/"weavon", "completions")
    doc.install "README.md", "THIRD_PARTY_NOTICES.md", "THIRD_PARTY_LICENSES.html", "third_party"
  end

  def caveats
    <<~EOS
      Weavon runs in Pandoc 3.14 mode when you start it with the name pandoc.
      Turn on drop-in mode by running
        weavon setup --as-pandoc
      Remove the pandoc link later by running
        weavon setup --unlink
    EOS
  end

  test do
    assert_match "weavon #{version}", shell_output("#{bin}/weavon --version")
    (testpath/"hello.md").write "# Hello\n\nSome *text*.\n"
    system bin/"weavon", "hello.md", "-o", "hello.html"
    html = (testpath/"hello.html").read
    assert_match '<h1 id="hello">Hello</h1>', html
    assert_match "<em>text</em>", html
  end
end
