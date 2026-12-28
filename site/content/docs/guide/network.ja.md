---
title: ネットワークアクセスを制御する
description: open、allowlist、blockedのネットワークモードでサンドボックスの通信先を制御し、実行中にポリシーを変更し、アクセスログを確認し、イントラネットへ接続する方法です。
---

サンドボックスは独自のネットワークデバイスを持ちません。すべての通信はkumobad内のプロキシを経由し、プロキシがサンドボックスのポリシーを適用して全接続を記録します。

| モード | サンドボックスが接続できる先 |
| --- | --- |
| `open`（デフォルト） | パブリックインターネット |
| `allowlist` | 指定したホスト名、`*.example.com`形式のサブドメイン、IPアドレスおよび範囲のみ（ポート80・443、または指定した`:port`） |
| `blocked` | なし |

プライベートアドレスおよびIPv6アドレスは、運用者が許可した場合のみ接続できます。ループバック、リンクローカル、クラウドメタデータ、ホスト自身のアドレスはモードにかかわらず常に接続できません。対象の一覧は[Always blocked](/http-api#always-blocked)を参照してください。

## サンドボックス作成時にポリシーを設定する

```sh
kumoba create --image default --network.mode allowlist --network.hosts pypi.org,files.pythonhosted.org -q
```

`kumoba run`でも同じオプションを指定できます。

`allowlist`モードではプロキシが接続のトンネリングのみを行うため、プロキシ経由の平文`http://`リクエストは`405 Method Not Allowed`になります。`https://`のURLを使うか、Debianのaptソースのように`http://`の提供元からパッケージを入れる場合は`open`モードの間に実行してください。

エントリにはIPアドレスやCIDR範囲を指定でき、任意のエントリで80・443以外の単一ポートを指定できます:

```sh
kumoba create --image default --network.mode allowlist \
  --network.hosts 10.20.0.0/16,git.example.com:7999,'[2001:db8::/32]:443' -q
```

IPアドレスや範囲のエントリはIPアドレス指定の接続に一致します。ホスト名による接続は、名前解決の結果が許可された範囲に入っても、ホスト名のエントリにのみ一致します。`10.20.0.0/16`のようなプライベート範囲やIPv6アドレスは、運用者が`KUMOBAD_ALLOW_PRIVATE_HOSTS`で同じポートを許可している場合にのみ接続できます。[Always blocked](/http-api#always-blocked)に含まれるアドレスは常に拒否されます。IPv6エントリは角括弧で囲んで`[2001:db8::7]`や`[2001:db8::/32]:443`のように書きます。CLIは`[`で始まるリストをJSONとして解釈するため、角括弧付きのIPv6エントリを1つだけ渡す場合は`'["[2001:db8::7]:8443"]'`とします。構文の詳細は[Allowlist entries](/http-api#allowlist-entries)を参照してください。

## サンドボックスのポリシーを変更する

起動中でも停止中でも更新できます:

```sh
kumoba update "$id" --network.mode allowlist --network.hosts pypi.org
```

起動中のサンドボックスでは、再起動なしで新しいポリシーが適用されます。新規接続は新しいポリシーに従い、許可されなくなった確立済みの接続は速やかに切断されて`revoked`として記録されます。`blocked`で起動したサンドボックスでも同様で、ネットワークを開くまでプロキシがすべての接続を拒否します。詳しくは[Change the network of a started sandbox](/http-api#change-the-network-of-a-started-sandbox)を参照してください。

シークレットを持つ停止中のサンドボックスは`blocked`に切り替えられません。シークレットはHTTPSプロキシで差し込まれるためです。先に`kumoba set-secrets "$id" secrets='[]'`でシークレットを削除してください。起動中のサンドボックスは即座に通信を遮断するために`blocked`へ切り替えられますが、ネットワークを開くかシークレットを削除するまでは再起動できません。

新しいポリシーでも、サンドボックスの各シークレットが対象とするホストへ到達できる必要があります。シークレットの対象ホストを外す場合は、到達できなくなるシークレットを同じ呼び出しで同時に削除します:

```sh
kumoba update "$id" --network.mode allowlist --network.hosts pypi.org --drop-unreachable-secrets
```

応答の`droppedSecrets`に削除されたシークレットの一覧が入ります。新しいポリシーと削除は両方まとめて適用されるか、どちらも変更されないかのどちらかになります。詳しくは[Narrow the network and drop secrets in one call](/http-api#narrow-the-network-and-drop-secrets-in-one-call)を参照してください。

## サンドボックスの接続先を確認する

```sh
kumoba access-log
```

各エントリにはサンドボックス、ホスト（IPアドレス指定の接続ではそのアドレス）、ポート、接続結果（許可、拒否、または許可されたが接続に失敗した`failed`）、送受信バイト数が記録されます。デフォルトでは直近2時間分を返し、`--since-ms`と`--until-ms`で期間を指定できます。

## イントラネットへの接続や企業プロキシ経由での通信

これらはデーモンの設定であり、kumobadの環境変数で指定します:

- `KUMOBAD_ALLOW_PRIVATE_HOSTS=gitlab.corp.example,10.20.0.0/16,10.30.0.0/16:5432`を設定すると、指定したプライベートホストと範囲への接続を許可します。エントリに`:port`または`:*`を付けない限り、ポートは80と443になります。IPv6範囲は常に角括弧付き（`[2600:1f18:abcd::/56]:443`）で書き、ここに列挙された場合のみ接続できます。[Always blocked](/http-api#always-blocked)のアドレスは引き続きブロックされます。
- `KUMOBAD_UPSTREAM_PROXY=http://proxy.corp.example:3128`を設定すると、`KUMOBAD_NO_PROXY`に含まれるホストを除き、外向きの通信をすべて指定したプロキシ経由で送ります。`KUMOBAD_ALLOW_PRIVATE_HOSTS`のホスト名エントリは直接接続されますが、範囲エントリは対象外です。`KUMOBAD_NO_PROXY`は範囲ではなくホスト名と単一アドレスを受け取るため、その範囲内のアドレスも直接接続したい場合は各アドレスを`KUMOBAD_NO_PROXY`に列挙してください。
- `KUMOBAD_PROXY_ROUTES_FILE=/etc/kumobad/proxies.json`を設定すると、サンドボックスごとの`egressRoutes`（先頭一致でホストパターンを`"direct"`または許可された`http://`/`https://`プロキシと書き込み専用Basic認証にルーティング）が有効になります。設定ファイルはサンドボックスを止めずに`SIGHUP`で再読み込みできます。フリート構成では各ホストの`GET /v1/info`が許可プロキシ情報を公開し、対応ホストへ自動配置されます。

すべての設定項目は[Configuration](/configuration)を参照してください。
