---
title: コーディングエージェントからkumobaを使う
description: kumobaのエージェントスキルで、Claude CodeやCodexなどのコーディングエージェントがサンドボックス、ネットワーク制限、シークレット、デスクトップを使えます。
---

シェルを使えるコーディングエージェントは、`kumoba` CLIですべての操作ができます。kumobaのエージェントスキルは、その使い方をエージェントに教えます。1回だけの`kumoba run`とサンドボックスを残す使い方の使い分け、ネットワークの制限とシークレットの渡し方、人が見ている前でデスクトップを見て操作する方法、後片付け、CLIのエラーとヒントの読み方です。スキルは参照ファイル付きの`SKILL.md`で、Claude Code、Codex、Cursorなどのエージェントが読める形式です。

始める前に、[kumobaをインストールして`kumobad`を起動](/ja/getting-started)しておきます。

## スキルをインストールする

プロジェクトにインストールします:

```sh
npx skills add Parassharmaa/kumoba
```

`-g`を付けるとすべてのプロジェクトに、`-a claude-code`を付けると1つのエージェントにだけインストールします。CLIは自身のバージョンに合ったスキルを表示できるので、インストールしなくてもエージェントが直接読めます:

```sh
kumoba skill             # SKILL.md
kumoba skill desktop     # 参照ファイルの1つ: arguments、desktop、errors、network
```

スキルに対応していないエージェントには、`AGENTS.md`に「kumobaを使う前に`kumoba skill`を実行して、その内容に従う」のような1行を加えます。

## エージェントにデスクトップを使わせる

スキルがあれば、エージェントはCLIだけでサンドボックスのLinuxデスクトップを見て操作できます。その様子はライブビューで見守れます。画面は`kumoba screenshot --settle`と`kumoba ui-tree`で確かめ、操作には`kumoba click`、`kumoba type`、`kumoba key`を使い、Chromiumでページを開くときは`kumoba-browse`を使います。サンドボックスの準備と、スキルのないエージェント向けに`CLAUDE.md`や`AGENTS.md`へ貼る指示は、[エージェントにデスクトップを操作させる](/ja/guide/desktop#エージェントにデスクトップを操作させる)にあります。

## スキルをCLIに合わせる

`npx skills add`は、リポジトリの`main`ブランチからスキルをコピーします。`kumoba skill`はインストール済みのCLIに組み込まれたスキルを表示するので、アップグレードの後は両者が異なることがあります。どちらの場合も、スキルはフラグの確認に`kumoba commands`と`kumoba <command> --help`を使うようエージェントに伝えます。これらは常にデーモンから届きます。

インストール済みのスキルを更新するには、`npx skills update`を実行します。

## 次のステップ

- すべてのコマンド、エラーコード、終了ステータスは[CLIリファレンス](/cli)にあります。
- [ネットワークを制御する](/guide/network)と[シークレットを使う](/guide/secrets)も参照してください。
