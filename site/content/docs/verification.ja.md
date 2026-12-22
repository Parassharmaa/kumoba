---
title: 形式検証 (Verus)
description: "kumobaがVerusを使い、VMメモリ配置、virtio DMA境界、ホストフォルダー制限、スナップショット、通信遮断、シークレット秘匿をコミットごとに数学的に証明する仕組み。"
---

単体テストはいくつかの代表例を確認します。形式検証は**すべての入力**に対して安全性が成り立つことを数学的に証明します。

kumobaは[Verus](https://github.com/verus-lang/verus)を使い、ホストとゲストの境界を守るRustコードのすぐ隣に数学的仕様を記述しています。すべてのコミットでCIの[`verus proofs`](https://github.com/Parassharmaa/kumoba/actions/workflows/ci.yml)ジョブがコードと仕様を論理式に変換し、Z3 SMTソルバーで違反が起き得ないことをコンパイル時に検証します。実行時のオーバーヘッドはゼロです。

## わかりやすく言うと

AIエージェントに信頼できないコードを実行させるとき、最も重要なのはVMとホストの境界にある小さな層（メモリ配置、仮想デバイスのリングバッファ、共有フォルダーのパス検証、外部通信フィルター、シークレットの置換・秘匿）です。

kumobaではこれらをテストだけに頼らず、数学的に証明しています。

- **コーディングエージェントの利用者向け**: 共有フォルダーからの脱出、ストリーム応答でのAPIキー漏洩、プライベートネットワークやクラウドメタデータへの不正接続を境界レベルで防ぎます。
- **インフラ・プラットフォーム担当者向け**: 内蔵Rust VMM（`kumoba-vmm`）自体がメモリ・virtqueue・vsock・ディスク・スナップショットの安全性を証明済みで、外部の`libkrun`パッチを維持する必要がありません。
- **セキュリティ審査・法人導入向け**: すべての証明はオープンソースで毎回のPRでCI検証され、手元でも1コマンドで再現できます。

## 証明している範囲

ワークスペース全体で**828個の証明義務（エラー0）**を5つのクレートにわたって検証しています。

| 領域 | クレート / モジュール | Verusで証明していること |
| --- | --- | --- |
| **ゲストメモリ配置とIRQ** | `kumoba-vmm` (`layout.rs`, `kernel.rs`, `cmdline.rs`) | x86_64・ARM64の全RAM領域、カーネル、ACPI/FDT、VMGenID、virtio-mmioスロットがページ整列され、オーバーフローせず、互いに重複せず、一意のGSI/SPIを持つこと。 |
| **Virtio通信とDMA境界** | `kumoba-vmm` (`virtio/mmio.rs`, `virtio/queue.rs`, `virtio/blk.rs`) | virtqueueの記述子チェーンが有限回で終了し、ゲストRAM外へのDMAやディスク容量外のセクター読み書きが起きないこと。 |
| **Vsockフロー制御** | `kumoba-vmm` (`virtio/vsock/state.rs`) | クレジット計算がオーバーフロー・アンダーフローせず、クレジット0での終了時もEOFを正しく届けること。 |
| **ホストフォルダー制限** | `kumoba-vmm` (`virtio/fs/policy.rs`) | FUSEのパス解決で`/`や`..`による脱出を拒否し、読み取り専用マウントへの書き込みフラグを遮断し、ハンドル数を上限内に収めること。 |
| **スナップショットと復元バリア** | `kumoba-vmm` (`lifecycle.rs`, `snapshot/sparse.rs`, `snapshot/format.rs`, `lib.rs`) | 全vCPU停止中のみスナップショットを実行し、非ゼロページを漏れなく保存し、互換性のないマニフェストをメモリ展開前に拒否すること。 |
| **ARM64トラップ・レジスタ解析** | `kumoba-vmm` (`backend/arm64/decode.rs`, `backend/arm64/regs.rs`) | `ESR_EL2`のMMIOアクセス幅・レジスタ番号・PSCI呼び出し分類が安全にデコードされること。 |
| **常時遮断アドレス** | `kumoba` (`egress/address.rs`) | ループバック、リンクローカル、クラウドメタデータ、IPv4埋め込みIPv6形式をポリシーに関係なく確実に遮断すること。 |
| **シークレットのストリーム秘匿** | `kumoba` (`secrets/scrub.rs`) | チャンク境界をまたいでもシークレットの先頭断片を漏らさず、最左最長一致で置換すること。 |
| **ライブビュー・デーモン制御** | `kumoba-view-codec`, `kumobad`, `kumoba-protocol` | 画面差分コーデックの境界、デーモンの接続・受付上限、プロトコルフレーミングの不変条件。 |

## 証明の外側（信頼計算基盤 / TCB）

形式検証は前提を明確にしてこそ信頼できます。以下はテスト・OS制限・コードレビューで担保する前提（TCB）です。

- ハードウェア仮想化（CPU、Linux KVM、Apple Hypervisor.framework / Virtualization.framework）
- ゲスト内のLinuxカーネル（`libkrunfw`）
- ホストOSの隔離機能（`openat2`、Landlock ABI 3、macOS Seatbelt）
- KVM/HVFシステムコール・ゲストRAM `mmap`・Apple silicon SIMDシムに限定した`unsafe`境界
- Rustコンパイラ、標準ライブラリ、Verus/Z3ツールチェーン

## 手元で検証する

```sh
bash scripts/verify.sh
```

固定バージョンのVerusを`.local/verus`に取得し、全クレートの証明を再検証します。通常の`cargo build`では証明コードは無視されるため、実行性能への影響はありません。

あわせて[セキュリティモデル](/security)と[仕組み](/ja/architecture)もご覧ください。
