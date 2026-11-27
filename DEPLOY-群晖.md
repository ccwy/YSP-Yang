# YSP-Yang 群晖 DS224+ 部署指南

## 一、这是什么
- 央视频 / CCTV 直播代理（Rust 单文件程序 `iptv-rust`），把上游直播流重新封装成本地 HLS。
- 内置频道表见 `channels.yaml`（央视 + 卫视），可自行增删。
- 运行时镜像基于 `scratch`，体积极小（约 7MB），无 shell、无 curl。
- 本项目源自 [judy-gotv/YSP-Yang](https://github.com/judy-gotv/YSP-Yang)，本仓库移除了原「注意事项」广告频道，并改为把镜像发布到 GitHub Releases。

## 二、接口
| 路由 | 说明 |
|---|---|
| `/list.m3u` | 订阅清单（播放器填这个地址） |
| `/live/<ch>.m3u8` | 单频道播放列表 |
| `/segment/<ch>/<id>.ts` | 切片 |
| `/channels` | 频道表 JSON |
| `/health` | 健康检查（含频道数、统计） |

## 三、机型适配（关键）
- DS224+ = Intel Celeron J4125，**x86_64 / amd64**，请下载 **amd64** 的镜像包。
- 镜像在 GitHub Actions 构建（`linux/amd64` + `linux/arm64`），以 `docker save` 的 `tar.gz` 形式发布到 **Releases**，**不依赖任何镜像仓库**。
- 导入后镜像名统一为 **`ysp-yang:latest`**；容器内固定监听 **8787**，对外端口可自定（示例 19980）。

## 四、部署步骤

### 1. 下载并导入镜像
1. 打开仓库 **Releases** 页，下载最新的 `ysp-yang-<版本>-amd64.tar.gz`。
2. 用 File Station 上传到 NAS，如 `/volume1/docker/ysp/`，SSH 导入：
```bash
cd /volume1/docker/ysp
sudo docker load -i ysp-yang-<版本>-amd64.tar.gz
# 若提示不支持 gzip： gunzip -c ysp-yang-<版本>-amd64.tar.gz | sudo docker load
```
导入后镜像名为 `ysp-yang:latest`。

### 2. 启动容器
**方式 A：命令行**
```bash
sudo docker run -d --name ysp-yang --restart unless-stopped \
  -p 19980:8787 -e TZ=Asia/Shanghai -e RUST_LOG=info \
  ysp-yang:latest
```

**方式 B：docker-compose（推荐）**
把仓库根目录 `docker-compose.yml` 放到 `/volume1/docker/ysp/`，执行：
```bash
cd /volume1/docker/ysp && sudo docker compose up -d
```

**方式 C：Container Manager 图形界面**
「容器」→「新增」→ 选本地镜像 `ysp-yang:latest` → 端口映射 `本地 19980 → 容器 8787` → 环境变量 `RUST_LOG=info`、`TZ=Asia/Shanghai` → 勾选自动重启 → 启动。

## 五、验证与使用
- 健康检查：`curl http://<NAS_IP>:19980/health` → 返回 `"ok": true`。
- 播放器订阅地址：**`http://<NAS_IP>:19980/list.m3u`**（VLC / PotPlayer / Kodi / TiviMate 均可）。

## 六、自定义频道（可选）
镜像自带频道表，不挂载也能跑。要改：
1. 把 `channels.yaml` 拷到 `/volume1/docker/ysp/channels.yaml`；
2. 在 compose 中启用 `volumes: - /volume1/docker/ysp/channels.yaml:/app/channels.yaml`；
3. 重启容器。
> 挂「文件」时请先建好该文件，否则 Docker 会建成目录，程序会兜底但文件会多套一层。

## 七、更新 / 卸载
```bash
# 更新：下载新 Release 的 tar.gz 后
sudo docker load -i ysp-yang-<新版本>-amd64.tar.gz
sudo docker rm -f ysp-yang
sudo docker run -d --name ysp-yang --restart unless-stopped -p 19980:8787 ysp-yang:latest
# 卸载
sudo docker rm -f ysp-yang
sudo docker rmi ysp-yang:latest
```

## 八、常见问题 / 风险
- **不要在本机构建**：Rust + wasmtime 在 J4125/2GB 上编译几乎必 OOM 且极慢，直接用 Releases 预构建镜像。
- **内存**：2GB 基础内存可运行（作者已针对低内存优化），多路并发观看建议升级到 6GB，用 `docker stats` 观察。
- **无容器内健康检查**：scratch 镜像没有 shell/curl，只能用外部访问 `/health` 判断。
- **上游依赖**：频道来自央视频(CMG)非官方接口，上游变更会导致播放失败（现在会返回错误而非跳转广告流）；仅个人合规测试用途，注意版权与当地法规。
- **外网访问**：如需公网，用 DSM 反向代理 + DDNS + HTTPS；HLS 切片多，注意上行带宽。
