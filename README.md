# YSP-Yang（央视频直播代理 · Rust 版）

把一个单文件 Rust 程序 `iptv-rust` 打包成极小的 Docker 镜像，把央视频/央视直播流重新封装成本地可用的 HLS，供播放器订阅。**本仓库已针对群晖（Synology）NAS 做了适配，并移除了原项目内置的「注意事项」广告频道。**

## 项目来源

- 上游原始项目：[`judy-gotv/YSP-Yang`](https://github.com/judy-gotv/YSP-Yang)（央视频直播代理 Rust 版）。
- 本仓库 [`ccwy/YSP-Yang`](https://github.com/ccwy/YSP-Yang) 基于上游整理而来，主要改动：
  1. 构建产物**不再推送 GHCR**，改为打包成 `docker load` 可直接导入的镜像包，**发布到 GitHub Releases**；
  2. 镜像统一使用 `latest` 标签（不把版本号写进镜像）；
  3. **移除内置的「注意事项」广告频道**（播放列表不再注入该频道，失败时也不再跳转到广告流，改为返回错误）；
  4. 增补群晖部署说明与 `docker-compose.yml`。
- 本项目仅用于**个人学习与技术研究**。直播源来自央视频（CMG）非官方接口，版权归原权利人所有；请在**遵守当地法律法规**的前提下使用，请勿用于商业用途或公开传播。

## 功能与接口

| 路由 | 说明 |
|---|---|
| `/list.m3u` | 订阅清单（播放器填这个地址） |
| `/live/<ch>.m3u8` | 单频道播放列表 |
| `/segment/<ch>/<id>.ts` | 视频切片 |
| `/channels` | 频道表（JSON） |
| `/health` | 健康检查（含频道数与统计） |

内置频道表见 `channels.yaml`（央视 + 卫视），可自行增删。

## 群晖 DS224+ 部署（Docker）

> DS224+ 是 Intel Celeron J4125、**x86_64（amd64）** 架构，请下载 **amd64** 版本的镜像包。
> 镜像由 GitHub Actions 构建并发布到 **Releases**，不依赖任何镜像仓库（GHCR）。导入后镜像名统一为 `ysp-yang:latest`。

### 步骤 1：下载并导入镜像
1. 打开本仓库的 **Releases** 页面，下载最新的 `ysp-yang-<版本>-amd64.tar.gz`。
2. 用 File Station 上传到 NAS，例如 `/volume1/docker/ysp/`，然后 SSH 导入：

```bash
cd /volume1/docker/ysp
sudo docker load -i ysp-yang-<版本>-amd64.tar.gz
# 若提示不支持 gzip，用： gunzip -c ysp-yang-<版本>-amd64.tar.gz | sudo docker load
# 导入后镜像名为 ysp-yang:latest
```

### 步骤 2：启动容器
**方式 A：命令行**
```bash
sudo docker run -d --name ysp-yang --restart unless-stopped \
  -p 19980:8787 \
  -e TZ=Asia/Shanghai -e RUST_LOG=info \
  ysp-yang:latest
```

**方式 B：docker-compose（推荐，可复现）**
把仓库根目录的 `docker-compose.yml` 放到 `/volume1/docker/ysp/`，执行：
```bash
cd /volume1/docker/ysp
sudo docker compose up -d
```

**方式 C：Container Manager 图形界面**
「容器」→「新增」→ 选择本地镜像 `ysp-yang:latest` → 端口映射 `本地 19980 → 容器 8787` → 环境变量可加 `RUST_LOG=info`、`TZ=Asia/Shanghai` → 勾选自动重启 → 启动。

## 使用方法

1. 启动后，浏览器访问健康检查：`http://<NAS的IP>:19980/health`，返回 `"ok": true` 即正常。
2. 播放器订阅地址填写：**`http://<NAS的IP>:19980/list.m3u`**
   - 支持 VLC、PotPlayer、Kodi、TiviMate 等主流播放器 / IPTV 客户端。
3. 端口 `8787` 是容器内固定端口（勿改），对外端口 `19980` 可自行调整（避开 DSM 占用的 5000/5001 即可）。

### 环境变量
| 变量 | 说明 | 默认 |
|---|---|---|
| `RUST_LOG` | 日志级别，设为 `info` 可看运行日志 | `warn` |
| `TZ` | 时区 | - |

## 自定义频道（可选）

镜像内已内置频道表，不挂载也能直接跑。要改频道：
1. 把 `channels.yaml` 拷到 `/volume1/docker/ysp/channels.yaml`；
2. 在 `docker-compose.yml` 中启用 `volumes: - /volume1/docker/ysp/channels.yaml:/app/channels.yaml`；
3. 重启容器。

> 注意：挂载「文件」时请**先创建好该文件**，否则 Docker 会把目标建成目录（程序虽有兜底，但文件会多套一层 `channels.yaml/channels.yaml`，容易混淆）。

## 从源码构建（可选）

```bash
docker build -f Dockerfile.rust -t ysp-yang:latest .
```

> 不建议在群晖 NAS 上本地编译：Rust + wasmtime 在低配 x86 CPU 上编译很慢且易内存不足，直接用 Releases 里的预构建镜像即可。

## CI：镜像如何发布

`.github/workflows/docker.yml`：推 `v*` 标签或手动触发后，Actions 分别构建 `linux/amd64`、`linux/arm64` 镜像，用 `docker save` 打包为 `tar.gz`，作为附件发布到对应的 **GitHub Release**。**不推送任何外部镜像仓库。**

发布新版本示例：
```bash
git tag v1.0.0
git push origin v1.0.0
```

## 免责声明

本项目作者不对直播源的有效性、稳定性做任何保证；上游接口随时可能变更。请自行评估并承担使用风险，仅限个人合规使用。
