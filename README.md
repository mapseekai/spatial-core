# spatial-core

Rust 底层 GIS 库，提供 GDAL 栅格与矢量处理分析、可取消的 PostGIS 事务写入、显式 GDAL 配置作用域，以及可选的 DuckDB 矢量分析后端。

本库不依赖外部服务进程或业务数据库即可编译并运行默认测试；算子注册、HTTP/RPC 接口、租户鉴权、任务调度与 DAG 编排由调用方负责。

## 模块概览

| 模块 | 职责 | 详细文档 |
| --- | --- | --- |
| `raster` | 栅格格式转换、重投影拼接、VRT、DEM、栅格化、矢量化、等值线、填洞、小区域过滤、元数据/像元查询、金字塔维护、栅格计算与重分类；另有 `convert` 低层句柄接口与 `tiling` 窗口规划 | [GDAL 处理与分析](docs/GDAL.md) |
| `vector` | 矢量格式转换与几何处理（裁剪、简化、加密、拆分、修复、SQL）、元数据查询、七种图层叠加、几何与覆盖检查/清理/简化 | [GDAL 处理与分析](docs/GDAL.md) |
| `dataset` / `operation` | 输入描述符 `Source`、借用式 `Control`、进度、取消、有界诊断、`Outcome<T>`、`Report` 与类型化 `Error` | [GDAL 处理与分析](docs/GDAL.md) |
| `postgis` | 面向普通表的单事务 `PostGisVectorWriter` / `PostGisRasterWriter`、精确字段契约、InDB/OutDB 栅格入库与数据库元数据 | [PostGIS 事务导入](docs/POSTGIS.md) |
| `duckdb`（可选 feature） | 本地/HTTP/S3 GeoParquet 与多格式矢量读取、参数化空间 SQL、Arrow 流式批次与 GeoParquet 1.1 输出 | [DuckDB 矢量分析](docs/DUCKDB.md) |
| `control` / `config::gdal` | 协作式取消 token `Cancellation`、统一错误分类 `SpatialError` / `ErrorCategory`、显式 GDAL 配置 `GdalOptions` 与线程局部配置作用域 | [GDAL 处理与分析](docs/GDAL.md) |

## 快速接入

在项目的 `Cargo.toml` 中添加 `spatial-core = "0.3.1"`。已有调用方可参考[迁移说明](#迁移已有调用方)核对依赖版本和 API。 [crates.io](https://crates.io/crates/spatial-core/0.3.1)

```toml
[dependencies]
spatial-core = "0.3.1"
# 如需 DuckDB 后端，用下面这行替换上面的依赖
# spatial-core = { version = "0.3.1", features = ["duckdb"] }
```

本地联调时，可以改用 `spatial-core = { path = "../spatial-core" }` 引用相邻的源码目录。

crate 导出名为 `spatial_core`，固定 Rust **1.98.1**（edition 2024）。所有同步 GDAL 与 DuckDB 操作应在调用方的 blocking 线程执行；PostGIS 异步 writer 自行管理 blocking reader，连接池与 Tokio runtime 由调用方提供。

## 常用示例

### 矢量转换与几何处理

```rust
use spatial_core::dataset::Source;
use spatial_core::vector::{Clip, Dimensions, Translate};

fn convert_roads() -> spatial_core::operation::Result<()> {
    let source = Source::new("roads.shp").open_option("ENCODING", "UTF-8");
    let report = Translate::new(source, "roads.gpkg")
        .driver("GPKG")
        .where_clause("class = 'primary'")
        .clip_source(Clip::Bounds([100.0, 20.0, 120.0, 40.0]))
        .simplify(0.001)
        .reproject_to("EPSG:3857")
        .dimensions(Dimensions::Xy)
        .layer_option("SPATIAL_INDEX", "YES")
        .run()?;
    println!("{} diagnostics", report.diagnostics().len());
    Ok(())
}
```

### 栅格转换、查询与分析

```rust
use spatial_core::raster::{
    Calculate, ExpressionDialect, Info, Resampling, StatisticsMode, Translate, Warp,
};

fn process_raster() -> spatial_core::operation::Result<()> {
    let info = Info::new("image.tif")
        .statistics(StatisticsMode::Approximate)
        .run()?;
    println!("{:?}", info.value().size);

    Translate::new("image.tif", "rgb.cog.tif")
        .driver("COG")
        .bands([1, 2, 3])
        .creation_option("COMPRESS", "DEFLATE")
        .run()?;

    Warp::new(["west.tif", "east.tif"], "mosaic.tif")
        .target_srs("EPSG:3857")
        .resolution(10.0, 10.0)
        .resampling(Resampling::Bilinear)
        .run()?;

    Calculate::new("sum.tif")
        .input("A", "a.tif")
        .input("B", "b.tif")
        .dialect(ExpressionDialect::Builtin)
        .expression("sum")
        .run()?;
    Ok(())
}
```

### 矢量覆盖检查与简化

```rust
use spatial_core::vector::{CheckCoverage, LayerSource, SimplifyCoverage};

fn simplify_parcels() -> spatial_core::operation::Result<()> {
    let parcels = LayerSource::new("land.gpkg").layer("parcels");
    let check = CheckCoverage::new(parcels.clone()).run()?;
    if check.value().is_valid() {
        SimplifyCoverage::new(parcels, "simplified.gpkg")
            .tolerance(0.5)
            .preserve_boundary(true)
            .run()?;
    }
    Ok(())
}
```

### PostGIS 事务导入

```rust
use spatial_core::postgis::vector::{PostGisVectorWriter, VectorSource};
use spatial_core::postgis::{PostGisClient, TableName, WriteControl};

async fn import_roads(pool: deadpool_postgres::Pool) -> spatial_core::postgis::Result<()> {
    let db = PostGisClient::from_pool(pool, tokio_postgres::NoTls);
    let report = PostGisVectorWriter::new(&db, TableName::try_new("gis", "roads")?)
        .target_srid(3857)
        .write(
            VectorSource::new("roads.gpkg").layer_name("roads"),
            &WriteControl::default(),
        )
        .await?;
    println!("committed {} features", report.feature_count);
    Ok(())
}
```

### 显式 GDAL 配置

本库不从当前工作目录隐式读取配置文件。通过 `GdalOptions::default().set("KEY", "VALUE")?` 传给各操作或 `VectorSource` / `RasterSource`，配置仅作用于执行线程并在退出或 panic 时恢复原值；Debug 输出隐藏配置值。进程初始化阶段可调用 `config::gdal::apply_gdal_options` 或 `config::gdal::load_config_file(path, override_env)`。

**并行读取矢量 VRT 和 GeoPackage** 时，部分 SpatiaLite 构建在关闭连接时会清理其他线程仍在使用的 XML 状态，导致挂起或崩溃。无需 SpatiaLite 的专用进程可在单线程启动时调用 `spatial_core::config::gdal::configure_parallel_worker()?`。该入口保留 XML 校验和并行度，未调用时沿用 GDAL 默认配置。依赖 SpatiaLite 的 SQL 请在独立进程执行。详见[进程配置与兼容方案](docs/GDAL.md#并行进程与-spatialite)。

## 迁移已有调用方

### 从 0.3.0 升级到 0.3.1

- 如需并行读取 VRT 和 GeoPackage，请按上文在专用进程启动时调用 `configure_parallel_worker()`。仅升级依赖不会改变默认配置。需要 SpatiaLite 的 SQL 请保留在独立进程中。
- 原有元数据字段继续可用。可用 `BandInfo::mask_flags()` 读取栅格掩膜标志，用 `DatabaseColumn::identity_generation()` 和 `VectorMetadata::declared_dimension()` 读取 PostGIS 自增列生成方式和坐标维度。
- GDAL 中断会保留原生错误原因。明确的本地输出路径探测错误会在写入前返回。DuckDB 预装扩展探测遇到权限等 I/O 错误时会保留原因，文件缺失仍按无效输入处理。按错误类别或阶段分支的调用方请核对处理逻辑。
- 8 个只读查询新增 `#[must_use]`。将警告视为错误的项目应使用返回值，或用 `let _ = …;` 明确忽略。

### 从 0.2.0 升级

- 使用 `PostGisClient::from_pool` 的项目需将直接依赖更新为 `deadpool-postgres = "0.15"`，并传入该版本的 `Pool`。 [PostGIS 接入说明](docs/POSTGIS.md)
- 启用 `duckdb` feature 的项目需部署适用于 DuckDB v2.0.1 的签名 Spatial 和官方 httpfs 扩展。直接依赖 `duckdb` 的项目需同步锁定 `=1.20001.0`。 [DuckDB 部署说明](docs/DUCKDB.md#1-构建与扩展部署)

### 从 0.1.0 升级

以下改动会影响旧代码的编译。只使用 Builder 并通过 `?` 传递错误的调用方通常无需调整。

| 旧用法 | 迁移方式 |
| --- | --- |
| 匹配 `operation::ErrorKind`、`ConfigError`、`PostGisError` 或 DuckDB 错误变体 | 导入 `spatial_core::control::SpatialError`，使用 `category()`、`is_cancelled()`、`is_outcome_unknown()`、`has_cleanup_failure()` 和各后端的判断方法。四类错误都提供 `backtrace()`。 |
| 从 `raster::convert` 接收 `anyhow::Error` 或 `GdalError` | 八个函数统一返回 `operation::Result`。参见 [GDAL 错误与句柄管理](docs/GDAL.md#显式关闭诊断与错误)。 |
| 用 `?` 将其他 GDAL 调用的错误转换为 `ConfigError` | 将配置和原生 GDAL 调用的错误分别转换为调用方的错误类型。配置 API 内部会处理 GDAL 错误并隐藏非法配置值。 |
| 导入 `spatial_core::raster::DataType` | 添加直接依赖 `gdal = "0.19"`，使用 `gdal::raster::GdalDataType`。 |
| 将 OGR 字段类型、子类型和几何类型当作整数使用 | 使用 `vector::OgrFieldType`、`OgrFieldSubtype`、`OgrGeometryType` 的 `name()` 或 `raw_code()`。几何类型另有 `has_z()`、`has_m()`。 |
| 从 `spatial_core::duckdb` 导入 `Value` 和 `arrow` | 直接使用 `duckdb::types::Value` 和 `duckdb::arrow`。见 [DuckDB 依赖与示例](docs/DUCKDB.md)。 |

[PostGIS 写入](docs/POSTGIS.md#失败与取消契约)遇到提交结果未知时，请先核对数据库。DuckDB 写入遇到发布后的清理错误时，请先检查已经发布的文件。

## 原生依赖与构建测试

核心原生依赖：GDAL 开发库与匹配的运行库、libclang（`gdal` 启用 `bindgen`）、C++17 编译器及 `pkg-config`，且 PROJ 数据目录须与 GDAL 安装匹配。

- 最低版本：构建与运行 GDAL 均须 `>= 3.7`；带空格/逗号/引号的矢量字段投影需 GDAL `>= 3.9`；`Calculate`、`Reclassify`、范围金字塔刷新与覆盖算法需 GDAL `>= 3.12`（`CheckCoverage` / `SimplifyCoverage` 需 GEOS `>= 3.12`，`CleanCoverage` 需 GEOS `>= 3.14`）。
- 版本兼容：macOS CI 固定 GDAL **3.12.2**；GDAL 3.13.3 的 C API 变更会导致 `gdal 0.19` 编译失败。Overlay 适配器要求构建头文件与运行库的主、次版本一致。

```sh
# 完整默认检查（结构、格式、Clippy、单元测试、Rustdoc、7 个自包含示例、diff 检查）
bash scripts/ci/check.sh

# 专用 PostGIS + postgis_raster 测试库回归
SPATIAL_CORE_TEST_POSTGRES_DSN='host=127.0.0.1 port=5432 user=postgres dbname=spatial_core_test' \
  bash scripts/ci/test-postgis.sh

# 可选 DuckDB 后端回归（需预置签名 Spatial 与官方 httpfs）
SPATIAL_CORE_DUCKDB_EXTENSION_DIR=/path/to/duckdb-extensions \
SPATIAL_CORE_DUCKDB_SPATIAL_PUBLIC_KEY=/path/to/spatial-public.pem \
  bash scripts/ci/test-duckdb.sh
```

隔离环境配置、macOS micromamba 安装与完整回归说明见 [TESTING.md](docs/TESTING.md)。

### 可运行示例

以下 7 个示例使用临时目录自动生成合成数据并自行清理，无需外部文件：

```sh
cargo run --locked --example raster_convert
cargo run --locked --example vector_convert
cargo run --locked --example raster_process
cargo run --locked --example vector_process
cargo run --locked --example inspect
cargo run --locked --example raster_analysis
cargo run --locked --example vector_analysis
```

## 许可

本项目适用 [All rights reserved](LICENSE)，未授予开源许可。第三方组件及上游代码片段的归属与许可见 [third-party-notices.md](docs/third-party-notices.md)。
