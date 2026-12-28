# oracle_4c24g_150GB_tokyo

在一台常开的 Linux 主机上自动抢 Oracle Cloud **东京（ap-tokyo-1）** 的
`VM.Standard.A1.Flex`：**4 OCPU / 24 GB 内存 / 150 GB 启动盘**。
每 5 分钟重试一次，创建成功后自动停止，以后也不会再创建。

## 架构

| 层 | 负责的事 | 代码 |
|---|---|---|
| 抢占引擎 | 签名调用 OCI API；"Out of host capacity" / 429 / 5xx / 断网时每 300 秒重试；遇到认证错误、OCID 错误或 LimitExceeded 时立即停止；断网后用同一个 `opc-retry-token` 重发，丢失回包也不会多建一台 | 上游 [deeplabua/oci-arm-catcher](https://github.com/deeplabua/oci-arm-catcher) **v0.1.11**，Rust，锁定在提交 `4719ecf`（`UPSTREAM.lock`） |
| 防重复 | 每次（重新）启动前，用签名的只读 `ListInstances` 检查租户里有没有活着的 A1；有的话就写 `DONE`，不再创建 | `app/bin/oci-guard.sh` |
| 守护 | 跑在 systemd 下：开机自启，崩溃后 60 秒重启，没有重启次数上限；永久性错误（退出码 3）不会反复重启；`DONE` / `STOPPED` 存在时不会再启动；用文件锁保证同一时间只有一个进程在抢 | `systemd/oci-a1-catcher.service`、`app/bin/run.sh` |
| 运维 | 预检（chmod 600、东京区、4/24/150/300 这几个参数）、discover、启停、状态、日志、通知 | `app/bin/ctl.sh`（命令名 `oci-a1`） |
| 测试 | 模拟 OCI 服务端会**校验真实的 RSA 签名**，覆盖 25 个场景：重试后成功、成功后不再创建、已有实例、LimitExceeded、401、SIGTERM、并发锁、分页 | `tests/` |

## 部署（在你的主机上）

```bash
cd /home/dylan
git clone https://github.com/ballonJourn/oracle_4c24g_150GB_tokyo.git
cd oracle_4c24g_150GB_tokyo
sudo ./deploy.sh                 # 默认持久化目录 /home/dylan/oci-a1；不创建实例，不启用服务
```

`deploy.sh` 会安装依赖（curl jq openssl xz git），创建系统用户 `ocia1`，
下载 v0.1.11 的发行版并**校验 sha256**。如果主机的 glibc 太旧导致发行版跑不起来，
会自动用源码在锁定的提交上编译。最后安装 systemd 单元（**不启用**）和 logrotate 配置。

部署后的目录（`/home/dylan/oci-a1`，属主 `ocia1`，目录 700，配置文件 600）：

```
bin/oci-arm-catcher        上游二进制
app/                       本仓库的脚本
conf/catcher.env           参数（OCID + 4/24/150/300）
conf/oci/config            OCI API 配置       ← 你自己放进来
conf/oci/oci_api_key.pem   OCI API 私钥       ← 你自己放进来，只放在这台机器上
conf/ssh.pub               登录新实例用的 SSH 公钥
conf/notify.env            可选：Telegram / Webhook / 自定义命令
state/DONE | STOPPED       状态标记
logs/catcher.log           日志（每周轮转）
```

## 配置和启动

```bash
# 1. API 密钥：在 OCI 控制台「我的概要信息 → API 密钥 → 添加 API 密钥」生成，
#    下载的私钥直接 scp 到这台机器，不要经过 git、聊天或网盘
cp oci_api_key.pem /home/dylan/oci-a1/conf/oci/oci_api_key.pem
cp /home/dylan/oci-a1/conf/oci/config.example /home/dylan/oci-a1/conf/oci/config
vi /home/dylan/oci-a1/conf/oci/config        # 粘贴控制台给出的 user / fingerprint / tenancy，region=ap-tokyo-1

oci-a1 fix-perms      # chown ocia1，目录 chmod 700，文件 chmod 600
oci-a1 discover       # 只读：打印 COMPARTMENT_ID / AVAILABILITY_DOMAIN / SUBNET_ID / IMAGE_ID
vi /home/dylan/oci-a1/conf/catcher.env       # 填入上面四个值；OCPUS/MEMORY_GB/BOOT_VOLUME_GB/RETRY_INTERVAL 不要改
oci-a1 check          # 只读预检；任何一项不对都会拒绝
oci-a1 start          # 再预检一次，然后 enable --now。从这一步开始才会真正创建
```

前提条件：东京区有一个带公网子网的 VCN（控制台「创建带 Internet 连接的 VCN」向导可以一键建好），
并且东京是你的主区域，或者账户已经订阅了东京区。

## 日常运维

```bash
oci-a1 status     # 服务状态、DONE/STOPPED、最近的日志
oci-a1 logs       # 实时跟踪日志
oci-a1 stop       # 停止并禁用
oci-a1 reset      # 解决问题后清除 DONE/STOPPED，再 oci-a1 start
journalctl -u oci-a1-catcher -f
```

| 情况 | 会发生什么 |
|---|---|
| Out of host capacity / 429 / 5xx / 断网 | 300 秒后再试（上游引擎负责） |
| 创建成功 | 写入 `state/DONE`（含实例 OCID），发送通知，服务退出，以后不会再启动 |
| 进程崩溃 / 被 OOM 杀掉 / 主机重启 | systemd 拉起，先跑防重复检查，再继续抢 |
| 认证失败 / OCID 错误 / LimitExceeded / 配置错误 | 写入 `state/STOPPED` 和原因，发送通知，**不会**反复重试；修好后 `oci-a1 reset && oci-a1 start` |
| `systemctl stop` | 干净退出，不写任何标记 |

## 升级

```bash
cd /home/dylan/oracle_4c24g_150GB_tokyo && git pull && sudo ./deploy.sh
```

配置文件永远不会被覆盖。如果服务正在运行，会自动换成新版本重启。

## 自测

```bash
# 需要先编译上游 v0.1.11（或者用 deploy 装好的二进制）
tests/e2e.sh /home/dylan/oci-a1/bin/oci-arm-catcher
```

测试只用临时生成的 RSA 测试密钥和本地模拟服务端，不联网，也不碰你的 Oracle 账户。

## 计费提醒

- 2026-06-15 之后，Always Free 的 A1 额度是 2 OCPU / 12 GB。按量付费账户据报道仍然免费
  使用 4 OCPU / 24 GB，但 Oracle 没有公开确认。创建之后请看「账单 → 成本分析」，并设置预算告警
  （例如 1.00，实际花费达到 100% 时发邮件）。
- 150 GB 启动盘算在 200 GB 免费块存储里，其他磁盘和备份也共用这 200 GB。
- 防重复检查会把租户里任何一台活着的 A1 都当成"已经有了"，所以这个服务永远不会建第二台 4 OCPU 实例。
