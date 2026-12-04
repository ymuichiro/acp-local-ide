# 配布前のライセンス確認

macOS の配布候補には、アプリ本体の MIT 原文、Lucide の通知、固定した Cargo 依存の通知を同梱します。配布する ZIP で通知原文と著作権表示の保持を確認します。[アプリのライセンス](../LICENSE) [macOS 配布手順](MACOS_DISTRIBUTION.ja.md)

## 同梱するものと出典

| 同梱物 | 出典と確認 |
| --- | --- |
| `LICENSE` | アプリ本体の MIT 原文。[原文](../LICENSE) |
| `LICENSE-LUCIDE` | 上流 Lucide 1.62.0 の原文。Lucide の ISC と、列挙された Feather 由来アイコンの MIT・著作権表示を含みます。32点の画面アイコンを固定版と照合します。[原文](../third_party/lucide/LICENSE) [素材の来歴](../third_party/lucide/provenance.json) |
| `THIRD-PARTY-CARGO.txt` | `Cargo.lock` と macOS 用の設定から `cargo-about 0.9.2` で再生成し、同梱する通知を照合します。開発専用依存を除き、ビルド依存を含みます。汎用雛形、原文の出典欠落、固定値の不一致がある場合は検査が失敗します。[設定](licenses-macos.toml) [TLS 依存の固定原文と来歴](../third_party/asn1-rs-impl/provenance.json) |
| SQLite | macOS の候補は `libsqlite3-sys 0.39.1` に含まれる SQLite 3.54.1 を組み込みます。`sqlite3.c`、`sqlite3.h`、`sqlite3ext.h` は公式 amalgamation と照合しました。SQLite 本体の扱いに加え、Rust のラッパー、バインディング、ほかの同梱物は個別に確認します。[SQLite の著作権説明](https://sqlite.org/copyright.html) [公式アーカイブ](https://sqlite.org/download.html) |

Google Chrome と GitHub Copilot CLI は利用者が別途導入します。アプリアイコンの編集元は [AppIcon.icon](../assets/macos/AppIcon.icon) にあります。開発プレビューにも、固定した macOS 依存から生成した通知を同梱します。[開発プレビュー用の通知](macos-cargo-license-inventory.txt)

## 公開前に残る確認

macOS のネイティブ部分は公開 AppKit、Foundation、CoreGraphics API を呼び出します。macOS の依存から `objc2` 系と `rfd` を外し、引き続き使う `core-foundation-sys` などの通知を含めます。配布時は使用する Xcode と SDK の契約版、同梱ファイルを最終 ZIP で確認します。[Apple の Xcode と SDK の契約](https://www.apple.com/legal/sla/docs/xcode.pdf)

Windows は開発プレビューです。将来配布する際は、現行ロックで Cargo 通知を再生成し、使用したコンパイラーや MinGW のランタイムについて、著作権とライセンス条件を確認します。GNU 候補の包装ではランタイム通知を `THIRD-PARTY-GCC-MINGW.txt` と `THIRD-PARTY-MINGW-W64.txt` に同梱します。[Windows 用設定](licenses-windows.toml) [Windows GNU 用設定](licenses-windows-gnu.toml)
