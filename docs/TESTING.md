# 构建与测试指南

本仓库固定使用 Rust **1.98.1**（edition 2024）与独立 `Cargo.lock`，所有 Rust 依赖均来自 crates.io。默认测试仅使用内存或临时目录生成合成数据；`testdata/points.geojson` 为 3 个合成点，不依赖外部数据或业务数据库。

## 1. 原生依赖

| 平台 / 功能 | 必备依赖 |
| --- | --- |
| 默认构建（GDAL + PostGIS 适配） | Rust 1.98.1（含 `rustfmt`、`clippy`）、Python 3.11+、GDAL 开发库与匹配运行库（>= 3.7）、`libclang`、C++17 编译器、`pkg-config` |
| 高版本 GDAL 分析能力 | GDAL >= 3.12（推荐 3.12.2）；`CheckCoverage`/`SimplifyCoverage` 需 GEOS >= 3.12，`CleanCoverage` 需 GEOS >= 3.14 |
| GDAL GeoParquet 导出 | 已安装 GDAL Parquet 驱动（如 `libgdal-arrow-parquet`） |
| 可选 `duckdb` feature | 额外需要 CMake、Ninja、OpenSSL、Autoconf/Automake/Libtool 及已构建签名的 Spatial + 官方 httpfs 扩展 |

注意：`gdal 0.19` 绑定不兼容 GDAL 3.13.3 的 C API 变更；Overlay C++17 适配器要求编译期 GDAL 头文件与运行库主、次版本一致。

### macOS 原生依赖隔离（GDAL 3.12.2）

macOS 上避免使用滚动更新的 Homebrew GDAL，改用 [micromamba](https://mamba.readthedocs.io/en/latest/installation/micromamba-installation.html) 从 conda-forge 安装固定版本的 `libgdal-core==3.12.2`，确保头文件、动态库、`pkg-config` 与 `PROJ_DATA` 来自同一 prefix（以下在 Bash 中执行）：

```sh
brew install llvm pkg-config
micromamba create --yes --name spatial-core-ci --override-channels --channel conda-forge \
  --strict-channel-priority 'libgdal-core==3.12.2'
eval "$(micromamba shell hook --shell bash)"
micromamba activate spatial-core-ci

export GDAL_HOME="$CONDA_PREFIX"
export GDAL_INCLUDE_DIR="$GDAL_HOME/include"
export GDAL_LIB_DIR="$GDAL_HOME/lib"
export GDAL_DATA="$GDAL_HOME/share/gdal"
export PROJ_DATA="$GDAL_HOME/share/proj"
export PROJ_NETWORK=OFF
export PKG_CONFIG_PATH="$GDAL_HOME/lib/pkgconfig"
export LIBCLANG_PATH="$(brew --prefix llvm)/lib"
export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-rpath,$GDAL_LIB_DIR"
export RUSTDOCFLAGS="${RUSTDOCFLAGS:-} -C link-arg=-Wl,-rpath,$GDAL_LIB_DIR"

bash scripts/ci/check-gdal.sh "$GDAL_HOME" 3.12.2
```

Conda 动态库使用 `@rpath`，因此 `RUSTFLAGS` 与 `RUSTDOCFLAGS` 均需附带 `-Wl,-rpath` 供主程序与 doctest 查找运行库。`check-gdal.sh` 会编译运行 C probe，校验头文件版本、运行库版本与实际加载的动态库路径一致。

### Ubuntu 24.04

```sh
sudo apt-get update
sudo apt-get install --yes --no-install-recommends \
  libgdal-dev gdal-bin libclang-dev pkg-config postgresql-client
```

## 2. 默认检查

```sh
bash scripts/ci/check.sh
```

脚本按顺序执行：

1. `scripts/ci/check-structure.py`：校验独立 manifest、registry 依赖、`snake_case` 路径及单文件测试归属。
2. `cargo fmt --all --check` 与 `cargo clippy --locked --all-targets -- -D warnings`。
3. `bash scripts/ci/test-gdal.sh` 分进程运行默认单元测试、集成测试和 doctest。标记为 `#[ignore]` 的 PostGIS 与可选 GDAL Parquet 测试不计入默认通过。
4. `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps`。
5. 运行 7 个自包含 GDAL 示例及 `inspect` / `vector_analysis` 的非 UTF-8 路径打开边界检查。
6. `git diff --check`。

只运行默认测试时也请使用 `bash scripts/ci/test-gdal.sh`。直接运行 `cargo test` 会绕过进程隔离，在受影响的 SpatiaLite 版本上，并行读写 GeoPackage 和校验 VRT 可能导致进程卡死或崩溃。

依赖缓存齐备后，直接调用 Cargo 时可加 `--offline`。检查脚本不会转发命令行参数。要让脚本中的所有 Cargo 命令离线运行，请设置环境变量。

```sh
CARGO_NET_OFFLINE=true bash scripts/ci/check.sh
```

## 3. 可选 GDAL GeoParquet 测试

系统或 conda 环境安装 GDAL Parquet 驱动（如 `libgdal-arrow-parquet==3.12.2`）后单独运行：

```sh
cargo test --locked --lib vector::translate::tests::optional_geoparquet_roundtrip -- --ignored --exact
```

## 4. PostGIS 真实数据库回归

必须使用新建、可丢弃的 PostgreSQL + PostGIS 数据库，严禁指向业务库。测试使用随机 schema 并在结束时清理。

### 前置条件

- 提前安装 `postgis` 与 `postgis_raster` 扩展。
- 测试用户具备创建 schema/表/索引/序列、设置会话级 `postgis.enable_outdb_rasters` / `postgis.gdal_enabled_drivers` 以及终止同用户 backend 的权限；DDL event trigger 回归需要超级用户权限。
- 协议故障代理测试需要 DSN 指定 TCP host（如 `127.0.0.1`）。
- OutDB 栅格回归要求 PostgreSQL 服务端能从**相同绝对路径**只读访问合成 TIFF（容器部署时将宿主机目录挂入容器同路径，并通过 `TMPDIR` 指定该目录）。

### 执行命令

```sh
export SPATIAL_CORE_TEST_POSTGRES_DSN='host=127.0.0.1 port=5432 user=postgres dbname=spatial_core_test'

psql "$SPATIAL_CORE_TEST_POSTGRES_DSN" -v ON_ERROR_STOP=1 \
  -c 'CREATE EXTENSION IF NOT EXISTS postgis;' \
  -c 'CREATE EXTENSION IF NOT EXISTS postgis_raster;'

bash scripts/ci/test-postgis.sh
cargo run --locked --example postgis_vector
cargo run --locked --example postgis_raster
```

未设置 `SPATIAL_CORE_TEST_POSTGRES_DSN` 时脚本直接报错退出。`test-postgis.sh` 仅筛选 `postgis::` 下的 ignored 测试，不会误触发可选 Parquet 或 DuckDB 用例。

若需验证 TLS 取消路径，可在外部测试工程中构造启用 `sslmode=require`、可信 CA 与主机名校验的 TLS connector，将同一 connector 传入 `deadpool_postgres::Manager` 与 `PostGisClient::from_pool`，确认 `pg_stat_ssl` 加密并在锁等待期间取消写入。

## 5. 可选 DuckDB 后端测试

按 [DUCKDB.md](DUCKDB.md) 构建签名 Spatial 扩展并预置官方 `httpfs` 后运行：

```sh
SPATIAL_CORE_DUCKDB_EXTENSION_DIR=/your/deployment/duckdb-extensions \
SPATIAL_CORE_DUCKDB_SPATIAL_PUBLIC_KEY=/your/trusted/spatial-public.pem \
  bash scripts/ci/test-duckdb.sh
```

- 脚本校验签名/构建脚本、执行 `duckdb` feature 下的 Clippy、`duckdb_install` 预装、普通单测、显式 `duckdb::` ignored 原生集成测试、Rustdoc 以及 `duckdb_vector` 示例。
- 集成测试需要本机 TCP socket（用于本地 HTTP/S3 fixture），覆盖多格式 GDAL 读取、损坏数据错误传播、NULL/EMPTY、列名冲突、凭据 scope/重定向拒绝、类型拒绝、取消与原子发布。
- CI 设置 `SPATIAL_CORE_DUCKDB_EXPECT_DEBUG=1` 并保留 Cargo 默认 Debug 信息，断言链接引擎启用了 Debug 分配器计数检查；请勿通过关闭 `CARGO_PROFILE_*_DEBUG` 绕过该验证。

## 6. 可运行示例

默认自包含示例（不依赖外部数据，在临时目录生成并校验输出）：

```sh
cargo run --locked --example raster_convert
cargo run --locked --example vector_convert
cargo run --locked --example raster_process
cargo run --locked --example vector_process
cargo run --locked --example inspect
cargo run --locked --example raster_analysis
cargo run --locked --example vector_analysis
```

以下示例以只读方式打开本地输入。无参数运行 `vector_convert` 时，示例退出后会清理临时输出。指定 `NEW_OUTPUT` 时，请使用尚不存在的路径。示例退出后会保留该输出。

```sh
cargo run --locked --example vector_convert -- INPUT NEW_OUTPUT DRIVER [LAYER]
cargo run --locked --example inspect -- raster /path/to/image.tif
cargo run --locked --example inspect -- vector /path/to/data.gpkg
cargo run --locked --example raster_analysis -- /path/to/image.tif
cargo run --locked --example vector_analysis -- /path/to/polygons.gpkg [LAYER]
```

## 7. GitHub Actions 与测试边界

| 工作流文件 | 覆盖范围 |
| --- | --- |
| `.github/workflows/ci.yml` | Ubuntu 24.04（`check.sh` + PostGIS 16/3.5 数据库回归与示例）与 macOS 15（conda GDAL 3.12.2 + `check.sh`） |
| `.github/workflows/gdal-parquet.yml` | Ubuntu 24.04 与 macOS 15 上的 GDAL 3.12.2 `optional_geoparquet_roundtrip` |
| `.github/workflows/duckdb.yml` | Ubuntu 24.04（`linux_amd64`）与 macOS 15（`osx_arm64`）分别安装签名扩展并运行 `test-duckdb.sh` |

CI 尚未覆盖 Windows、真实 AWS S3、TLS PostgreSQL、muparser 正向计算（取决于运行环境的 GDAL 构建选项）以及生产级持续并发负载。

默认检查和 DuckDB 功能检查共用 `test-gdal.sh`，后者向两组测试都传入 `--features duckdb`。并行组仅为本次命令设置 `SPATIALITE_LOAD=NO`，保留 XML 校验和默认测试并行度。依赖 `ST_Buffer` 的 SQL 用例在独立进程中以 `SPATIALITE_LOAD=YES` 精确运行，脚本要求该用例恰好通过一次，零匹配或被忽略都会使检查失败。详见 [GDAL 并行配置约定](POSTGIS.md#6-gdal-配置预算与错误分类)。签名扩展回归、示例与生产代码沿用原有配置。

### DuckDB 构建缓存

推送到 `main` 和推送标签时，同一提交、同一平台的任务排队执行，两个平台仍可并行。若 `main` 先通过，标签任务可复用已签名的 Spatial 扩展、公钥、构建清单和 ccache 保存的 C++ 编译结果。标签任务也会独立执行全部测试。若标签先启动且没有可用缓存，两个任务仍可能分别构建。

缓存键包含系统和平台、编译器和 ccache 版本、DuckDB 依赖声明、工作流、原生构建与签名脚本及补丁。只有 `main` 推送的任务通过后才写入缓存。私钥、Cargo 的 `target` 和包含绝对路径的安装目录均不缓存。每次都会下载官方 `httpfs`，重新安装并验签 Spatial，检查 Debug 分配器并执行专项测试。

在 GitHub Actions 手动运行 **DuckDB vector backend** 时，默认从空缓存构建。勾选 `use_cache` 可复测缓存命中，在 **Restore signed Spatial and C++ objects** 和 **Show C++ cache statistics** 步骤查看命中结果。
