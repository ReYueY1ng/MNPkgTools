# MNPkgTools

Mini World（迷你世界）`.pkg` 资源工具链：**解包 / 回包 / 检查**。

## 构建

```bash
cd MNPkgTools
cargo build --release          # 产物 target/release/mnpkgtools
```

## CLI

```bash
# 概览（布局、条目数、零长度条目数；--json 供脚本/GUI 消费）
mnpkgtools info <pkg> --json

# 列条目
mnpkgtools list <pkg> --pattern '*miniui*'

# 无损解包（回包必需）：原始字节 + mnpkgtools.manifest.json
mnpkgtools extract <pkg> --output DIR --raw [--jobs N]

# 可读形态解包（容器剥离，可选纹理解码为 PNG）
mnpkgtools extract <pkg> --output DIR --decode-textures [--images-only]

# 回包（按 manifest 还原名称/顺序/索引字段；--verify 重新读回逐条比对）
mnpkgtools pack DIR --output OUT.pkg [--create] [--layout block|direct28|dual44_28] [--index-format inline|wrapped] [--verify] [--jobs N]

mnpkgtools extract-one <pkg> <index|name-pattern> -o FILE

# 下载零长度远程资源占位条目（common_res.pkg 的 60034 条 resources/minigame/remotes/*）
# 默认 --layout mirror（按资源原路径写回）；载荷默认拆掉容器头，只留资源自身字节
mnpkgtools download <pkg|提取目录> --output DIR
mnpkgtools download <pkg> -o DIR --raw                              # 保留容器头（= 包里存的原始载荷，可回包）
mnpkgtools download <pkg> -o DIR --decode-textures                  # 纹理容器解码为 PNG（与 --raw 互斥）
mnpkgtools download <pkg> -o DIR --layout cache                     # 改成 asset_cache 寻址 <hash[0:2]>/<hash>
mnpkgtools download <pkg> -o DIR --config devices/game_setting.json # 从 m_RemoteUrlList 取 CDN base
mnpkgtools download <pkg> -o DIR --from-cache asset_cache           # 已有缓存直接拷贝，不走网络
mnpkgtools download <pkg> -o DIR --pattern '*remotes*' --limit 100 --jobs 16 [--dry-run]

# 解包时顺带下载远程资源（无需先跑 download）：回包可带上真实远程内容
mnpkgtools extract <pkg> -o DIR --raw --download-remote [--download-from-cache asset_cache]
                                              [--download-base-url URL] [--download-jobs N]

mnpkgtools dump-index  <pkg> -o index.bin
```

要点：

- **输出契约**：`-q/--quiet` 抑制 `[*]`/`[+]` 信息行（`[!]` 警告与 `[-]` 错误仍可见，`--json` 下警告是
  `{"event":"warn"}`）；`--json` 下 `xxtea`/`dump-index` 也只发 JSON 事件；`extract`/`download` 的摘要
  与 JSON 统计含 `textures_skipped`（进了解码器但未解成 PNG 的纹理数，逐条原因带 index+name，最多 10 行）
  与 `zero_alpha_opaque`（alpha 全 0、已按不透明写出的纹理数，见下条）；
  `extract` 有失败条目或 `--download-remote` 有下载失败时退出码 1；`extract-one` 找不到条目或
  条目为 0 字节时退出码 1；stdout 被提前关闭（`| head`）时正常退出。
- **纹理解码覆盖**（`--decode-textures`）：容器剥离后按 `asset_type` 解 base mip 为 PNG —— Alpha8 / RGB24 /
  RGBA32 / ARGB32 / **BGRA32 (0x0E)** / **RGBAHalf (0x11，16 位浮点）** /
  BC7 / **ASTC 4x4 (0x30) / ASTC 6x6 (0x32)** / **R8 (0x3F)** / CRN，另有「payload = w×h/2」的 BC1 兜底；
  **cubemap（0x1D CRN 与 0x11）输出十字**（4×3 格、`(4·w)×(3·h)`、空位透明；槽位实测，见 §八.7）。
  **alpha 全 0 的纹理按不透明写出**（RGB 逐字节不变）：这些图源里 alpha 就是常量 0（crunch 把常量 alpha 存成
  单个端点，实测 0），忠实解出来在任何看图器里都是空白；游戏里的材质不采样 alpha，所以看起来正常。
  `--keep-zero-alpha`（`extract` / `extract-one` / `download`）保留解出来的 0。
- **零长度条目不再跳过**：远程资源/占位配置（如 `resources/minigame/remotes/...`）会落盘为
  0 字节文件并记入 manifest，回包时原样还原。
- **路径穿越安全**：`game_script.pkg` 的条目名全部是 `../script/...`；解包时剥离 `..`、绝对路径、
  盘符等，永远写在输出目录内（也不穿过输出目录内已有的符号链接），**原名逐字节保留在 manifest**，
  回包按原名写回。
- **回包契约**：`pack` 只接受 `extract --raw` 的目录（`manifest.extract.raw == true`）；
  默认解包是可读形态，会被 `pack` 明确拒绝并提示。
- **并行与内存**：`extract` / `pack` 默认按 CPU 数并行（`-j/--jobs`，`0` = 自动，`1` = 串行）。
  `extract` 把条目切成 256 条的块分给 worker，每个 worker 自带独立文件句柄和 1 MiB 块缓存；
  `pack` 边读边写、按批并行 LZ4，不再把整包 payload 读进内存再复制一份——`common_res.pkg`
  这类 1.5 GB 未压缩的包，峰值内存从约 2× 包体积降到几十 MiB。输出与串行版逐字节一致。
- **block 块尺寸**：当前版本的 block 布局用 262144 字节块（`--block-size` 默认值）；老版本客户端
  （pkg type 73/76，wrapped 索引）用 131072 字节块。回包会把未压缩流严格切成对应尺寸的块
  （大文件跨块）；块过大时游戏会报 `Package Asset Read File Error`。
- 包头 `u32[0]` 是引擎认的 **pkg version**（启动日志 `first package version %d`，当前构建 160086）；
  `u32[1]` 是 **pkg type**（当前 9/12，老版本 73/76）。`--pkg-version` / `--pkg-type` 可覆盖，
  默认继承源包；兼容旧参数名 `--field0` / `--version`。
- 支持三种索引布局：`block`（`game_script.pkg`/`first_res.pkg`/`common_res.pkg` 等）、`direct28`
  （`material_res.pkg`）、`dual44_28`（`engine_res.pkg`）。`block` 有两种索引编码：当前客户端的
  `inline`，以及老客户端（1.42–1.46）的 `wrapped`（块表在 LZ4 索引外、条目可带 hash2、条目自身可 LZ4）；
  读取时按 pkg type 自动识别，回包时从 manifest 继承，`--index-format` 可显式指定。
- **多版本支持**：`extract`/`list`/`info`/`extract-one` 可直接读 1.42 到当前版本的 block/direct 包；
  老版本的 wrapped 索引会还原成同样的条目/名称/偏移，`extract --raw` 后的 manifest 记录
  `index_format` 与 `block_size`，`pack` 会按原格式写回（老客户端仍可加载）。
- **下载远程资源（`download`）**：pkg 里的零长度条目（如 `resources/minigame/remotes/...`）是占位符，
  真正的字节在 CDN 上。工具按索引记录里的 **16 字节 hash** 直取：`<base>/<hash>`（默认
  `https://engine.mini1.cn/assets`），**无需登录/签名**。默认 `--layout mirror` 按资源原路径写回；
  `--layout cache` 写游戏 `asset_cache` 的 `<hash[0:2]>/<hash>` 寻址；载荷默认**拆掉容器头**（只留资源字节），
  `--raw` 保留容器头（可回包），`--decode-textures` 把纹理容器解码成 PNG（与 `--raw` 互斥）；
  支持 `--from-cache` 复用本地缓存、`--pattern/--limit`、`--jobs`、`--dry-run`、`--report` 以及（全局）`--json`。
  `extract --raw --download-remote` 则把下载内容写成回包可用的原始载荷（manifest 记为 `raw`，可直接 `pack`）。

## 从零创建新 pkg（不是修改原包）

```bash
mnpkgtools pack mypkg_src --output mypkg.pkg --create --verify          # 无需先解包，也不用写 manifest
mnpkgtools pack mypkg_src --output mypkg.pkg --create --layout direct28 --pkg-version 1 --pkg-type 1
mnpkgtools pack mypkg_src --output mypkg.pkg --create --layout block --index-format wrapped \
    --pkg-version 72679 --pkg-type 73 --block-size 131072              # 老版本客户端
```

- `--create` 在 manifest 不存在时按目录生成（条目名=相对路径、按名排序、全部 raw、0 字节文件保留），
  并把 manifest 写到目录内，之后重复运行/GUI 都直接可用；需要排除文件或自定义顺序时，可改用
  `python3 scripts/make_manifest.py` 先生成再编辑。
- 生成阶段即拒绝会被净化的名字（`..`、盘符、控制字符、Windows 保留名 `con.txt` 等）与空目录；
  符号链接不打包。
- 头部 `pkg_version/pkg_type` 建议镜像目标槽位（`--pkg-version/--pkg-type` 可覆盖，默认 160086/9）；
  布局选 `block`（小文件多，当前 inline / 老版本 wrapped）或 `direct28`（单文件独立寻址）。
- 新包能否被游戏加载取决于客户端编译死的 pkg 表（名称/期望版本）。

## 测试

```bash
cargo test          # 单元测试 + tests/roundtrip.rs（三布局 + wrapped 编码往返、路径穿越负例）
```

## CI 与预发布

`.github/workflows/ci.yml` 在 Linux/Windows 上执行测试与 release 构建，并用 Android NDK
交叉编译 `arm64-v8a`、`armeabi-v7a`、`x86_64` 三个 ABI。推送 `v*` 标签时，所有构建通过后会
自动创建带二进制附件的 GitHub **pre-release**：

```bash
git tag v0.2.0
git push origin v0.2.0
```

## License

MIT，见 [LICENSE](LICENSE)。
