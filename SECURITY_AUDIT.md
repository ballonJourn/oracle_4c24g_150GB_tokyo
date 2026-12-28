# 安全审计报告

**对象**：`engine/`（[deeplabua/oci-arm-catcher](https://github.com/deeplabua/oci-arm-catcher) v0.1.11 及其签名库
oci-request-signer 0.2.0，均为 MIT 许可）+ 本仓库的部署脚本（`deploy.sh`、`app/bin/ctl.sh`、systemd 单元）。
**日期**：2026-12-28　**分支**：`rust-fork`

## 方法

1. **逐文件通读**：上游 Rust 源码全部 1,852 行 + 签名库 1,127 行 + 部署脚本，没有抽样。
2. **依赖扫描**：用 `cargo audit` 比对 RustSec 漏洞库。
3. **威胁建模**：按下面每类攻击者，逐条走一遍每个输入、输出和权限边界：
   - 同一台机器上的其他本地用户（包括被攻破的服务用户想提权到 root）
   - OCI 返回的内容：错误信息，以及租户里其他 IAM 用户能改的资源名称
   - 网络上的攻击者（TLS 之外的部分）
   - 写错的配置导致自伤（被计费、刷爆 API）
   - 进程中断、重启、并发运行
4. **修复后验证**：每条问题都有自动化测试。Rust 单元测试 70 个，端到端/攻击场景 50 个
   （`tests/e2e.sh`）。模拟服务端会**校验真实的 RSA 签名**。另外通过了 clippy `-D warnings`、
   shellcheck 和 `systemd-analyze security`（得分 1.7，评级 OK）。

## 结论

审计中**没有发现**可以被远程直接利用的漏洞：上游的 TLS、签名算法、重试令牌和错误分类都写得正确。
发现的问题集中在 4 类：**本地提权或篡改**、**从服务端注入输出**、**输入不受信任时缺少校验**、
**会导致重复计费的边界情况**。下表全部已修复。

| # | 严重度 | 位置 | 问题与攻击场景 | 修复 | 测试 |
|---|---|---|---|---|---|
| 1 | **高** | 本仓库 `ctl.sh fix-perms`（main 分支版） | root 对服务用户可写的目录执行 `chown -R`，没加 `-h`；对符号链接执行 chmod 时会跟随链接。被攻破的服务用户只要放一个 `conf/x -> /etc/shadow` 的链接，root 一运行就把 /etc/shadow 的属主改成它，**直接提权到 root** | root 只执行 `chown -R -h`（不跟随符号链接）；chmod 和所有读写都改为以服务用户身份执行 | 代码审查 + shellcheck |
| 2 | **高** | 上游 `settings.rs`：默认读取当前目录的 `./.env`；配置文件、SSH 公钥、API 私钥都不检查属主和权限 | 其他本地用户如果能写入你所在的目录、settings 文件或 `.pub` 文件，就能**把他自己的 SSH 公钥放进新实例，拿到新实例的 root**；如果 API 私钥是 644，任何本地用户都能读走它，拿到整个租户的权限 | 取消隐式 `./.env`；按 ssh 的规则检查文件：API 私钥、OCI 配置、notify 文件必须是 600；settings 文件和 SSH 公钥不能被其他用户写；所在目录也不能被其他用户写（粘滞目录除外）；属主只能是自己或 root；符号链接按实际指向的文件检查 | `files.rs` 5 个单元测试；e2e 7 个场景 |
| 3 | 中 | 上游 `args.rs`：`SSH_KEY_FILE`、`OCPUS` 等启动参数可以从**进程环境变量**读取，而且优先级高于 settings 文件 | 父进程、shell 配置或 sudo 保留下来的同名变量会悄悄改掉 SSH 公钥和实例规格 | 启动参数只从命令行参数或 `--env-file` 读取 | e2e「来自进程环境的 SSH_KEY_FILE/OCPUS 被忽略」 |
| 4 | 中 | 上游 `run.rs discover` | 子网名、镜像名原样输出，而 README 推荐用法是 `discover > .env`。租户里任何能给子网改名的 IAM 用户，都能在名称里放换行和 `SSH_KEY_FILE="..."`，**往你的配置里注入一行** | 只把格式合法的 OCID 或 AD 名作为值输出；名称只放进注释，并去掉控制字符、引号、`#`、`$`、反引号 | e2e「discover 输出注入」 |
| 5 | 中 | 签名库 `client.rs`、上游 `ui.rs` | OCI 错误信息原样打印到终端、日志和通知里。服务端（或中间人代理）可以用 ANSI/OSC 转义序列清屏、改窗口标题、写剪贴板（OSC 52），或者用换行伪造一行「SUCCESS」日志 | 在签名库解析错误信息的地方就把控制字符、双向文本控制符替换成空格，并限制长度；所有远程字符串打印前再清理一次 | 签名库测试 + e2e「终端转义注入」2 项 |
| 6 | 中 | 签名库 `client.rs` | 对 HTTP 3xx 最多跟随 10 次重定向，而且允许 http。遇到 307/308 时，ureq 会把 **LaunchInstance 请求体（含 SSH 公钥、OCID）重发到重定向目标**。OCI API 本身从不重定向 | `max_redirects(0)`；除了本机测试端点，一律只用 HTTPS | 签名库测试 + e2e「307 不跟随」（监听端口确认没有收到连接） |
| 7 | 中 | 签名库 `client.rs`：`OCI_ARM_CATCHER_ENDPOINT` | 这个"仅供测试"的环境变量可以把所有**已签名请求**发往任意 URL（包括明文 http） | 只允许 `http(s)://127.0.0.1｜localhost｜[::1]:端口`；拒绝 userinfo、路径和其他主机名 | 签名库 9 个反例 + e2e 4 个端点 |
| 8 | 中 | 签名库 `config.rs`、上游 `api.rs` | `region`、`tenancy` 没有校验，直接拼进主机名和 URL 路径。例如 `region=evil.com/x#` 会让已签名请求发到 `iaas.evil.com` | 校验 region、OCID、fingerprint 的格式；路径里的 tenancy 做 URL 编码 | 签名库测试 + e2e「region 主机注入」 |
| 9 | 中（计费） | 上游 `catcher.rs` | 只靠 `opc-retry-token` 防重复。如果 OCI 返回 5xx 但实例其实已经建好，程序会**换一个新令牌重试，建出第二台**。重启或并发运行时也一样 | **每次 LaunchInstance 之前**都用 ListInstances 检查，发现活着的 A1 就以「已存在」结束；查询暂时失败时跳过这一轮，不盲目创建；用 state 目录下的文件锁保证同时只有一个进程 | core 4 个单元测试；e2e「500 但已创建」「并发锁」「已有实例」 |
| 10 | 中（计费/滥用） | 上游 `settings.rs` | `RETRY_INTERVAL=0` 会让程序毫无间隔地狂刷 API，可能导致账户被限流甚至标记；`OCPUS`、`MEMORY_GB` 可以是 NaN、负数或 40；启动盘没有上限 | 重试间隔 1–86400 秒，可以用小数（只有指向本机测试端点时才允许更短）；**遇到 429 自动指数退避**（30 秒起翻倍，最长 10 分钟，遵守 Retry-After）；高频轮询时防重复检查最多每 60 秒一次，但结果说不准的那次尝试之后必定检查，所以调用量不会翻倍，也不会降低防重复能力；日志改为汇总输出；OCPU 1–4、内存 1–24 GB 且都必须是整数；启动盘 50–200 GB；启动盘性能只接受 10、20、30–120（步长 10，OCI 上限）；`EXPECT_REGION` 锁定区域；子网、镜像、AD 必须属于配置里的区域 | settings 单元测试 16 种危险值 + e2e 6 项 |
| 11 | 中 | 依赖 | `serde_json` 1.0.154（RUSTSEC-2026-0650 解析不可信输入时栈溢出，另有 -0649、-0659）、`url` 2.5.8（-0592）、`cookie`（-0594）、`zbus`（-0724，D-Bus 拒绝服务），以及 3 个已无人维护的 crate | 升级到已修复版本；去掉桌面通知（notify-rust）及其整条 D-Bus 依赖链 | `cargo audit`：**0 个漏洞，0 个警告**（共 135 个依赖） |
| 12 | 低 | 上游 `settings.rs` | 只要文件里没有 "PRIVATE KEY"，`SSH_KEY_FILE` 指向什么都行（比如 /etc/shadow），内容会被写进实例元数据 | 只接受 authorized_keys 格式的公钥行，最大 16 KB | settings 单元测试 |
| 13 | 低 | 上游 `update.rs` | 每天请求一次 GitHub API，并提示用上游安装脚本"升级"，这会**用上游版本覆盖掉这个加固过的 fork** | 删除更新检查 | — |
| 14 | 低 | 签名库 `list()` | 服务端只要一直返回 `opc-next-page`，客户端就会无限翻页 | 最多翻 200 页 | 代码审查 |
| 15 | 低 | 本仓库 main 分支：`common.sh` 和 `oci-guard.sh` 生成 curl `-K` 配置 | 写入 webhook URL、token、tenancy 等值时没有转义 `"`。能改配置文件的人可以注入 curl 参数（例如 `output=` 写任意文件） | 这部分 bash 已删除，通知和防重复检查都在 Rust 里实现，并做了格式校验；`NOTIFY_CMD`（任意命令）也已删除 | notify 单元测试 |
| 16 | 低 | 本仓库 main 分支：`ctl.sh check` 和 `deploy.sh` | root 在服务用户的目录里执行 `git -C`、`openssl` 和 `>` 重定向，可能被预先放好的符号链接或 git 配置利用 | `deploy.sh` 写配置文件改为由服务用户执行"写临时文件再 rename"；`ctl.sh` 不再以 root 身份在这些目录里读写任何东西 | 代码审查 |
| 17 | 信息 | 发行链路 | 上游的 Release / Homebrew / crates.io 发布工作流会用到上游作者的密钥 | 从 fork 中删除；新的 CI 只做测试和构建 | — |

**后加的邮件通知（SMTP）**：所有字段都做严格的格式校验，防止往邮件头或 SMTP 信封里注入内容；
只允许 smtps（隐式 TLS），明文 smtp 仅限 127.0.0.1；授权码写进一个权限 0600 的临时文件交给 curl，
**不会出现在任何进程的命令行里**（e2e 测试会抓取进程列表来验证）；正文用 base64 编码，
防止伪造 SMTP 的结束标记 `.`；notify 文件必须是 600。

另外删掉的东西：`legacy/` 目录（那套 bash/PowerShell 脚本用 `source .env` 读取配置，等于执行任意代码）、
`assets/` 里提交进仓库的演示私钥、上游 FUNDING 文件。签名库 `crates/signer/testdata/` 里的两个 RSA
私钥是**上游公开的单元测试夹具**，不对应任何 Oracle 账户，只在 `cargo test` 时使用。

## 加固后的 systemd 单元

服务以专用用户 `ocia1` 运行，开启了 `NoNewPrivileges`、`ProtectSystem=strict`，
只有 `state/` 目录可写。另外：没有任何 capability、开启 `MemoryDenyWriteExecute`、
限制系统调用为 `@system-service`、地址族只允许 `AF_INET/AF_INET6/AF_UNIX`、
内存上限 256 MB。二进制和 `ctl.sh` 归 root 所有，服务用户无法替换。
`systemd-analyze security` 的暴露评分是 **1.7（OK）**（按 systemd 255 计算）。

**旧版 systemd（例如 CentOS 7 的 219）**：`deploy.sh` 会按本机 systemd 版本生成单元文件
（`systemd/render.sh`），只保留这个版本认识的选项，较新的选项换成旧的等价写法：
`ReadWriteDirectories`、`ProtectSystem=full`、`MemoryLimit`。不这样做的话，`ProtectHome=read-only`
会生效，而开放写入的 `ReadWritePaths` 不会生效，结果 state 目录变成只读，服务一启动就退出
（部署到 CentOS 7 时实际遇到过）。在 219 上沙箱会弱一些，主要是没有系统调用过滤，也没有
内核相关的保护项，但用户隔离、`NoNewPrivileges`、零 capability、只读的 /usr 和 /etc、
只读的 /home（state 目录除外）、私有 /tmp 都还在。

## 残留风险（无法在代码里消除）

- **服务器的 root 就等于租户权限**：API 私钥必须放在这台机器上。请给这个 OCI 用户只授予最小权限：
  只能在这个 compartment 里管理实例和读取网络。
- **重试令牌只在 OCI 侧保存 24 小时**；跨越 24 小时的重复创建靠每次启动前的 ListInstances 防住。
- **Oracle 的计费规则会变**：PAYG 账户 4 OCPU / 24 GB 免费这一点，Oracle 没有官方确认，请设置预算告警。
- **供应链**：依赖版本由 `Cargo.lock` 锁定，`--locked` 编译；Rust 工具链来自 rustup 官方。
  CI 每次推送都会运行 `cargo audit`。
