# oracle_4c24g_150GB_tokyo

在一台常开的 Linux 主机上自动抢 Oracle Cloud **东京（ap-tokyo-1）** 的 `VM.Standard.A1.Flex`：
**4 OCPU / 24 GB 内存 / 150 GB 启动盘（120 VPU/GB，Ultra High Performance）**。每 1.5 秒重试一次（遇到 429 自动退避），创建成功后自动停止，以后也不会再创建。

程序本体在 `engine/`：它是 [deeplabua/oci-arm-catcher](https://github.com/deeplabua/oci-arm-catcher)
v0.1.11 的文件（MIT 许可，不含 git 历史），在此基础上做了安全加固并加了新功能。
**全部改动和审计结论见 [SECURITY_AUDIT.md](SECURITY_AUDIT.md)。**

## 相对上游的主要改动

- **防重复创建**：每次 LaunchInstance 之前先用 ListInstances 检查。发现活着的 A1 就以「已存在」结束。
  OCI 返回 5xx 但实例其实已建好、进程重启、同时跑了两份程序，都不会建出第二台（第二台会计费）。
- **服务模式**：`--state-dir` 目录下有三个文件：`DONE` 表示实例已存在，之后永远不再创建；
  `STOPPED` 表示遇到永久性错误，需要人工处理；`lock` 保证同一时间只有一个进程。
- **服务器通知**：邮件（SMTP）、Telegram 或 Webhook，代替只能在桌面上用的通知。
- **安全加固**：共 17 项，包括文件权限检查（ssh 式）、不读当前目录的 `.env`、不跟随重定向、
  只用 HTTPS、清理服务端返回文本里的控制字符、限制参数范围并锁定区域、依赖漏洞清零。
- 删除了更新检查、上游的发布流程，以及用 `source .env` 读配置的 legacy 脚本。

## 部署（vm127546）

```bash
cd /home/dylan
git clone -b rust-fork https://github.com/ballonJourn/oracle_4c24g_150GB_tokyo.git
cd oracle_4c24g_150GB_tokyo
./deploy.sh      # 安装 Rust（放在 /opt/oci-a1-build，不碰系统环境），跑全部测试，编译，安装；不创建实例
```

然后：

```bash
# 1. 用 scp 把 OCI API 私钥传到这台机器，再装进去（属主 ocia1，权限 600），并删掉上传的副本
oci-a1 install-key /root/oci_api_key.pem && shred -u /root/oci_api_key.pem

# 2. OCI 配置：参照模板写一份，fingerprint 等值从控制台添加 API 密钥时显示的「配置文件预览」复制
#    （以 ocia1 身份编辑，root 不直接写服务用户的目录）
runuser -u ocia1 -- cp /home/dylan/oci-a1/conf/oci/config.example /home/dylan/oci-a1/conf/oci/config
runuser -u ocia1 -- vi /home/dylan/oci-a1/conf/oci/config
oci-a1 fix-perms

# 3. 只读：打印 OCID，粘贴到 conf/catcher.env（OCPUS/MEMORY_GB/BOOT_VOLUME_GB/RETRY_INTERVAL/EXPECT_REGION 不要改）
oci-a1 discover
runuser -u ocia1 -- vi /home/dylan/oci-a1/conf/catcher.env

# 4. 只读预检：检查文件权限、配置、区域、4/24/150 这几个参数和重试间隔，以及是否已有 A1 实例
oci-a1 check

# 5. 开始抢。只有这一步会真正创建实例。间隔很短时，日志每 5 分钟汇总一行
oci-a1 start
```

可选：在 `/home/dylan/oci-a1/conf/notify.env` 里配置邮件、Telegram 或 Webhook（文件权限必须是 600），
然后运行 `oci-a1 notify-test`，它会在和正式服务**相同的 systemd 沙箱**里发一条测试消息。

## 日常运维

| 命令 | 作用 |
|---|---|
| `oci-a1 status` | 服务状态、DONE/STOPPED、最近的尝试记录 |
| `oci-a1 logs` | 实时跟踪日志（journald） |
| `oci-a1 stop` | 停止并禁用服务 |
| `oci-a1 reset` | 解决问题后清除 DONE/STOPPED，然后再 `oci-a1 start` |
| `git pull && ./deploy.sh` | 升级：重新测试、编译、安装；配置文件永远不会被覆盖 |

| 情况 | 会发生什么 |
|---|---|
| Out of host capacity / 5xx / 断网 | 1.5 秒后再试（`RETRY_INTERVAL`）|
| 429 被限流 | 自动退避：30 秒，之后翻倍，最长 10 分钟；有 Retry-After 时按它等；一旦请求不再被限流，就恢复 1.5 秒 |
| 防重复检查 | 至少每 60 秒检查一次；每次结果说不准（5xx、断网）之后，下一次创建前一定先检查 |
| 查询实例列表暂时失败 | 跳过这一轮，不盲目创建 |
| 创建成功，或发现已有 A1 | 写入 `state/DONE`，发送通知，进程退出；systemd 以后不会再启动它 |
| 认证失败 / OCID 错误 / LimitExceeded / 配置错误 | 写入 `state/STOPPED` 和原因，发送通知，**不会**反复重试 |
| 崩溃 / 被 OOM 杀掉 / 主机重启 | systemd 60 秒后拉起，先做防重复检查再继续 |

## 目录结构

```
engine/        Rust 源码（cli / core / signer 三个 crate）
deploy.sh      构建并安装
app/bin/ctl.sh 运维命令 oci-a1
systemd/       加固过的服务单元（systemd-analyze security 评分 1.7）
config/        catcher.env / notify.env 模板
tests/         e2e.sh 和会校验 RSA 签名的模拟 OCI 服务端（50 个场景，含攻击场景）
```

部署后的 `/home/dylan/oci-a1`：`bin/` 和 `app/` 归 root 所有（权限 755）；
`conf/` 和 `state/` 归 `ocia1` 所有（目录 700，文件 600）。

## 计费提醒

启动盘性能 `BOOT_VOLUME_VPUS_PER_GB=120` 不在免费额度内：超出默认 10 VPU 的部分按 $0.0017 / VPU / GB / 月收费，
150 GB 每月约 $28。改成 10 就不收这笔费用。

Always Free 的 A1 额度在 2026-06-15 之后是 2 OCPU / 12 GB。按量付费账户据报道仍然免费使用 4/24，
但 Oracle 没有官方确认。实例建好后请看「账单 → 成本分析」，并设置预算告警。
150 GB 启动盘和其他磁盘、备份共用 200 GB 的免费块存储额度。
