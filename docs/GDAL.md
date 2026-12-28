# GDAL 转换、处理与分析

`spatial-core` 的 GDAL 能力按“具体操作 Builder + 共享执行原语 + 私有 FFI”组织。顶层模块直接提供 `raster::*` 与 `vector::*` 操作，共享 `dataset::Source`、`vector::LayerSource`、`operation::*`、`control::Cancellation` 与 `config::gdal::GdalOptions`。

所有操作均为同步执行，不包含通用 `Operation` trait、算子目录、DAG 调度或内置线程池。异步应用应将调用放入自身的 blocking 线程。

## 1. 模块与入口总览

### 栅格操作（`spatial_core::raster`）

| 入口 | 返回值 | 职责 |
| --- | --- | --- |
| `Translate` / `NativeTranslate` | `Report` | 格式转换、波段选择、像元类型、窗口裁切、尺寸、重采样、NoData 与创建选项 |
| `Warp` / `NativeWarp` | `Report` | 多源拼接、重投影、范围/分辨率/尺寸、cutline、warp 与 transformer 选项 |
| `BuildVrt` / `NativeBuildVrt` | `Report` | 虚拟拼接与波段堆叠（不复制像元） |
| `Dem` / `NativeDem` | `Report` | hillshade、slope、aspect、TRI、TPI、roughness 与 color-relief |
| `Rasterize` / `NativeRasterize` | `Report` | 矢量按常量或属性烧入栅格 |
| `Polygonize` | `Report` | 分类栅格转面要素 |
| `Contour` | `Report` | 间隔或固定高程等值线（支持 3D 线） |
| `FillNodata` | `Report` | 复制至新 GTiff 后对指定波段填洞插值 |
| `Sieve` | `Report` | 复制至新 GTiff 后过滤小斑块 |
| `Info` | `Outcome<RasterInfo>` | 元数据、波段、可选缓存/计算统计与直方图 |
| `PixelInfo` | `Outcome<PixelSample>` | 按像素索引或地理坐标查询像元值与有效性 |
| `BuildOverviews` / `ClearOverviews` / `RefreshOverviews` | `Report` | 内置或外置金字塔的创建、清除、全量刷新与区域刷新 |
| `Calculate` | `Report` | 多输入同网格栅格表达式计算（MuParser / Builtin） |
| `Reclassify` | `Report` | 精确值、Rust `RangeBounds` 区间、NoData 与未匹配值映射 |
| `convert` | 底层结果 | 接受既有 GDAL 句柄的低层转换函数，供内部与 PostGIS 复用 |
| `tiling` | 纯计算 | 独立于数据库的惰性分块与 overlap 窗口规划 |

### 矢量操作（`spatial_core::vector`）

| 入口 | 返回值 | 职责 |
| --- | --- | --- |
| `Translate` / `NativeTranslate` | `Report` | 格式转换、图层/属性/空间过滤、SQL、重投影、维度控制、裁剪、简化、加密、集合拆分与几何类型转换 |
| `Info` | `Outcome<VectorInfo>` | 图层、属性字段、多几何列、CRS 及可选快速/精确计数与范围 |
| `Overlay` | `Report` | 双图层有方向叠加（Intersection / Union / SymDifference / Identity / Update / Clip / Erase） |
| `CheckGeometry` | `Outcome<GeometryCheck>` | 单要素几何有效性及可选简单性检查 |
| `CheckCoverage` | `Outcome<CoverageCheck>` | 面集合共享边界、重叠与缝隙检查 |
| `CleanCoverage` | `Report` | 面覆盖吸附、缝隙清理与合并 |
| `SimplifyCoverage` | `Report` | 保持共享边界拓扑的整体简化 |

## 2. 共享执行模型与资源契约

### 输入与控制

- `dataset::Source` 拥有路径（或 `Source::gdal_name` 传入的 VSI/连接名）、`allowed_drivers` 与 `open_option`。构造不做 I/O；Unix 本地路径保留原始字节，不做有损 UTF-8 转换。
- `vector::LayerSource` 封装单个输入图层（`Source`、可选图层名与过滤条件）。省略图层名仅允许单图层数据集，多图层输入必须显式指定。
- `operation::Control<'a>` 借用可选 `Cancellation` 与 `FnMut(&Progress) -> ControlFlow<()> + Send`，无需 `'static`。空 `Control` 不安装原生回调；安装回调时，私有桥接串行化调用闭包（兼容 `warp -multi` 等多线程回调）、在用户回调内隔离 CPL 诊断状态并捕获 panic，避免跨 C ABI unwind。
- 取消属于协作式：进入原生 I/O 前检查 token，执行期依赖 GDAL 回调点中止。没有进度回调的原生路径（如部分无 fast feature count 的矢量或 SQL 路径）无法保证中途响应取消。

### 参数分层与配置作用域

- **数据选项**　`Source::open_option`（`-oo`）、`dataset_option`（`-dsco`）、`layer_option`（`-lco`）、`output_open_option`、`creation_option`、`warp_option`、`transformer_option` 和 `overview_option` 按 GDAL 作用阶段分别传入。执行操作时，库会拒绝空键、含 `=`、`:`、空白字符或 NUL 的键，以及含 NUL 的值。
- **线程配置**　`GdalOptions::set` 和 `try_set` 在写入配置时拒绝空键以及含 NUL 的键或值。键中可以包含 `=`、`:` 或空白字符。通过检查不保证 GDAL 能识别该配置。
- `GdalOptions` 通过线程局部作用域覆盖打开、执行与关闭全过程，正常退出或 panic 均恢复原线程值。`GDAL_CACHEMAX` 等进程级全局配置仍由应用初始化阶段负责。
- `Native*` 入口接受 GDAL utility argv 数组（不含程序名、输入输出路径及 shell 引号），保留原生覆盖语义与参数顺序，并在准备阶段按 ASCII 大小写不敏感拒绝 `-oo`、`-if` 与 `--config`。

### 并行进程与 SpatiaLite

在 SpatiaLite 5.1.0 的部分构建中，关闭只读 GeoPackage 连接也会[清理进程共享的 XML 状态](https://www.gaia-gis.it/fossil/libspatialite/tktview/855ef62a68b9ac6e500b54883707b2876c390c01)。此时另一线程若正在校验 OGR 矢量 VRT，就可能停滞或崩溃。不同文件和独立数据集句柄仍共享这份状态。需要考虑 VRT 间接引用的 SQLite / GeoPackage、临时输出及同一进程中直接使用 GDAL 的代码。

无需 SpatiaLite 的专用进程在**单线程启动阶段**先加载应用配置，再调用下列入口。成功后才打开数据集、启动工作线程或接受请求。

```rust
fn init_worker() -> spatial_core::config::gdal::Result<()> {
    spatial_core::config::gdal::configure_parallel_worker()
}
```

该调用先完成驱动注册，让 GDAL 读取 `GDAL_CONFIG_FILE`，再固定 `SPATIALITE_LOAD=NO` 和 `GDAL_XML_VALIDATION=YES`。这两项是 GDAL 配置，不能通过 `Source::open_option` 设置。它们不会改变任务并行度。原生 XML 校验仍需 GDAL 具备 libxml2 支持并能找到 `ogrvrt.xsd`。

- **高层接口**在 `GdalOptions` 作用域内优先采用这两项设置，覆盖数据集的打开、使用和关闭。早先创建的选项和工作线程上的局部配置无法覆盖它们，退出后恢复原线程值。S3 凭据、超时等其他选项沿用原规则。
- **低层接口**如 `raster::convert` 使用调用方管理的句柄，依赖进程设置。调用方须确保直接使用 GDAL、其他绑定或其他版本的库时也遵守这两项设置，尤其不要在线程上另行覆盖。
- 启动线程自身存在冲突的局部配置时，初始化会报错。启用后，本库拒绝通过 `GdalOptions` 和 `apply_gdal_options` 写入冲突值。配置文件加载只限启动阶段，勿在处理请求时重新加载配置或切换进程角色。
- 需要 **SQLite 方言** `ST_Buffer` 等 SpatiaLite 函数时，由调用方启动独立的单任务进程，在该进程中保留扩展加载并跳过上述初始化。可用多个独立进程并行执行。库不会自动派发任务，也不在同一进程内临时重新启用扩展。

未调用此入口的程序继续使用原配置。此入口自 0.3.1 起提供。仍使用 0.3.0 的应用可在启动时先用 `gdal::DriverManager::count()` 完成驱动注册，再调用 `spatial_core::config::gdal::apply_gdal_options(&[("SPATIALITE_LOAD", "NO"), ("GDAL_XML_VALIDATION", "YES")])?`。旧版本需要应用自行保证后续所有调用都遵守这些设置。

### 显式关闭、诊断与错误

导入 `spatial_core::control::SpatialError` 后，可用 `category()`、`is_cancelled()`、`has_cleanup_failure()` 和 `is_outcome_unknown()` 判断主错误与清理结果。GDAL 操作可再用 `stage()` 定位执行阶段，或用 `is_invalid_argument()`、`is_unsupported()`、`output_exists()`、`is_callback_panicked()` 等方法细分错误。配置错误提供 `is_invalid_option()`、`is_embedded_nul()`、`is_file_probe()` 和 `is_gdal()`。要查看失败位置，在进程启动前设置 `RUST_LIB_BACKTRACE=1`，再读取错误的 `backtrace()`。

低层 `raster::convert` 的八个函数统一返回 `operation::Result`。传入的源和原地写入的目标始终由调用方管理。成功返回 `Dataset` 时，调用方应先关闭输出，再关闭源。失败时库会关闭自己创建的输出，`cleanup_errors()` 单独保留关闭失败。进度回调返回 `false` 表示取消，回调 panic 可单独判断。低层接口保留 CPL 错误编号并隐藏敏感诊断文本。算法只返回失败状态而没有原生诊断时，错误中保留操作名和状态码。

```rust
use std::error::Error as _;
use gdal::errors::GdalError;
use spatial_core::operation::Error;

fn native_cause(error: &Error) -> Option<&GdalError> {
    error.source()?.downcast_ref::<GdalError>()
}
```

- 写入 Builder 在返回 `Ok(Report)` 前显式调用 `GDALClose` 并检查返回值与本次调用的 CPL 错误状态。进度达到 100% 时，关闭仍可能失败。查询操作返回 `Outcome<T>`（`value()`、`report()`、`into_parts()`），不返回借用原生句柄的对象。
- `Report` 与 `Error` 保留最多 **64 条** GDAL 诊断，每条最多 **4 KiB**。如果前 64 条全是警告，首条失败会替换最后一条警告。丢弃条目或截短文本时，`diagnostics_truncated()` 返回 `true`。
- `operation::Error` 携带执行阶段、`OutputState`（`NotModified` / `MayHaveChanged`）以及分别保留的输出和输入关闭错误。清理失败时仍可查询主错误。

### 输出与别名保护

- 类型化创建入口要求输出为不存在的本地路径，不覆盖已有文件、目录或已知伴随文件（GPKG 的 journal/WAL/SHM、Shapefile 的 `.dbf`/`.shx`/`.prj`/`.cpg` 等）。未受测的多文件驱动须输出到调用方独占的新空目录，或改用 `Native*` 入口。
- 写前基于 `GDALGetFileList`、规范化路径、软/硬链接、目录包含关系及已知伴随文件检查输入输出重叠；DEM 颜色表与 Warp 可识别本地 cutline 同样参与检查。该预检不提供跨进程原子锁，目标目录须由调用方独占。
- 失败或取消可能遗留部分产物，库不自动删除用户目录文件或承诺回滚；重试前须检查 `Error::output_state()`。

## 3. 矢量转换与处理（`vector::Translate`）

默认行为为 `WriteMode::CreateDataset`，不重投影、不降维、不修复几何、不跳过失败要素。

### 写入模式

| `WriteMode` | 前提 | 行为 |
| --- | --- | --- |
| `CreateDataset` | 输出数据集不存在 | 创建新数据集，支持多图层转换 |
| `CreateLayer` | 数据集已存在、目标图层不存在 | 仅创建指定图层；Shapefile 目标须为目录 |
| `ReplaceLayer` | 数据集与目标图层均存在 | 删除并重建目标图层，保留其他图层 |
| `AppendFeatures` | 数据集与目标图层均存在 | 按字段名追加要素；预检 schema、多几何列名称/顺序及语义 CRS 等价 |

- 更新模式单次只处理一个图层，要求显式 `layer_name`（仅允许字母数字、`_`、`-`）；图层名不得以 `-` 开头。
- `AppendFeatures` 不允许 `-lco`、字段投影、SQL 输入及几何处理选项；需要组合时先输出中间文件或使用 `NativeTranslate`。
- 类型化入口禁止通过驱动选项传入 `OVERWRITE`、输出 `PRELUDE_STATEMENTS` 或破坏预检的 `LAUNDER` 组合。

### 几何处理与驱动限制

- `clip_source`、`simplify`、`segmentize` 使用源坐标单位；`clip_destination` 在重投影后使用目标坐标单位。Builder 调用顺序不改变 GDAL 内部处理顺序；简化与顶点加密须分步执行。
- 指定具体 `GeometryType`（如 `MultiPolygon`）时必须同时设置 `Dimensions`，防止 Z/M 维度被原生转换丢弃；`PromoteToMulti`、`ConvertToLinear`、`ConvertToCurve` 省略维度时默认保留原维度。
- `explode_collections` 会改变要素数量并重新分配 FID。Buffer、dissolve 与属性计算通过 `sql(query, SqlDialect::Sqlite)` 执行，依赖 GDAL 内置 SQLite/GEOS 支持。
- 常见驱动行为：
  - **GeoPackage**：源数据含名为 `fid` 的普通属性列且值与内部 FID 不一致时，GPKG 默认拒绝；显式设置 `.layer_option("FID", "row_id")` 可保留该列。
  - **Shapefile**：中文属性需按需指定 `.layer_option("ENCODING", "UTF-8")`；字段名会被驱动截短并在诊断中记录警告。
  - **FlatGeobuf**：GDAL 3.12 下部分字符串 NULL 读回时可能表现为空串。
  - **GeoParquet**：导出依赖已安装的 GDAL Parquet 驱动。

## 4. 栅格转换、处理与金字塔

### 转换与算法语义

- **Translate / Warp**：Translate 的 `assign_srs` 仅改标签，重投影使用 `Warp`。多输入 `Warp` 按输入顺序叠加，持有所有源句柄直至输出关闭。
- **BuildVrt**：生成引用源文件的虚拟数据集，源文件在后续读取期间必须保持可达。`BuildVrt` 与 `NativeBuildVrt` 在写前拒绝携带 `Source::open_option` 的输入；需保留打开选项时，先用 `Translate` 输出代理 VRT，再对代理 VRT 执行拼接。
- **COG 与 FillNodata 临时文件**：中间文件写入独占临时子目录（优先在 `CPL_TMPDIR` 下创建，否则位于本地输出目录），关闭后自动清理，避免覆盖同目录可预测文件。
- **FillNodata / Sieve**：先将输入完整复制到新 GTiff，再就地处理目标波段；要求所有输入波段像元类型一致。`Sieve` 接受 8/16/32 位有符号或无符号整数；`FillNodata` 实际插值仅接受 `Float32` 及 8/16 位整数（全有效输入直接复制，跳过插值）。显式 `Mask::Band` 要求 `UInt8` 波段。
- **Polygonize / Contour / Rasterize**：
  - `Polygonize` 默认使用有效性掩膜与 `Int64` 通道；浮点分类须显式 `floating_values(true)`（受 GDAL `Float32` 精度限制）。
  - `Contour` 仅直接接受全有效或单波段 NoData 掩膜；独立 mask、alpha 或多波段联合 `NODATA_VALUES` 元组须先归一化或显式 `ignore_mask(true)`。
  - `Rasterize` 常量烧入与属性烧入互斥；`assign_srs` 只改标签，不重投影。

### 金字塔维护（`BuildOverviews` / `ClearOverviews` / `RefreshOverviews`）

- 金字塔入口显式修改已有目标或其 `.ovr` 文件，需要保护原件时先调用 `Translate` 复制。
- 默认 `OverviewStorage::External`，不隐式回退存储方式。当前支持 GeoTIFF（内置/外置）与 VRT（外置）；拒绝 COG 内改、`OVERVIEW_LEVEL` 打开选项、内外置混合以及指向其他数据集的外置概览。
- `RefreshOverviews` 按实际物理概览层刷新，不新增层级；全量刷新调用 `GDALRegenerateOverviews`，区域刷新要求非旋转仿射网格，并保持窗口外像元与未选层级不变。

## 5. 数据查询与空间分析

### 只读查询（`raster::Info` / `raster::PixelInfo` / `vector::Info`）

- `BandInfo.mask_flags` 保留 GDAL 原始整数。`band.mask_flags()` 返回 `raster::MaskFlags`，可分别检查 `is_all_valid()`、`is_per_dataset()`、`is_alpha()` 和 `is_nodata()`。标志可组合，`bits()` 返回完整原值，`unknown_bits()` 仅返回未识别的位。
- 统计与直方图默认不计算；矢量要素数与范围默认 `ScanMode::Fast`，不可快速获取时返回 `None`，不触发全表扫描。
- 统计计算在临时单源派生视图上执行，保留原数据集的地理信息与打开选项，绝不向源文件或 `.aux.xml` PAM 回写。统计针对存储像元值，不自动应用 scale/offset。
- `PixelInfo` 通过完整六参数仿射逆变换定位（支持旋转影像，不支持仅 GCP/RPC 定位），以 `PixelValue` 精确保留 `Int64`/`UInt64` 原值；计算统计与直方图拒绝 `Int64`/`UInt64` 波段，避免浮点视图改变大整数的 NoData 判定。

### 栅格计算与重分类（`Calculate` / `Reclassify`）

- `Calculate` 使用具名输入（如 `input("NIR", ...)`）与从 1 开始的波段引用（`NIR[1]`），要求所有输入 CRS、尺寸与仿射网格一致。`ExpressionDialect::MuParser` 需要 GDAL 编译时启用 muparser，缺失时返回 `Unsupported`；`Builtin` 不依赖 muparser。输出必须物化，拒绝生成依赖临时代理的 VRT/GDALG。
- `Reclassify` 使用 `value`、`range`（Rust `RangeBounds`）、`nodata` 与 `unmatched`（默认 `Error`），写前拒绝区间重叠、精确值重复或分类值与 `output_nodata` 冲突。`Reclassify` 仅校验所选波段，不受同数据集中其他波段类型影响；`Calculate` 校验绑定数据集的全部波段。
- 两者均支持逐波段标量 NoData，但在创建输出前拒绝宽整数（`Int64`/`UInt64`）、独立 mask/alpha 以及多波段联合 `NODATA_VALUES` 元组。

### 矢量叠加（`vector::Overlay`）

- 支持七种有方向叠加：`Intersection`、`Union`、`SymDifference`、`Identity`、`Update`、`Clip`、`Erase`。两侧须为有效 XY 线性几何且 CRS 一致；不自动降维或修复。
- 保留双方字段时默认添加 `input_` / `method_` 前缀防止冲突；显式清空参与侧字段列表时输出零个业务属性字段。
- 底层通过私有 C++17 输出层适配器按要素过滤低维接触结果并提升同维 Multi 类型；要求编译期 GDAL 头文件与运行库主、次版本一致。

### 几何与覆盖拓扑（`CheckGeometry` / `CheckCoverage` / `CleanCoverage` / `SimplifyCoverage`）

- 检验发现的无效几何、重叠或缝隙作为 `Outcome` 业务结果返回，不视作执行错误；`issues_output` 可将完整问题几何写出至新图层。
- 覆盖算法面向 XY 面集合，所有容差与缝隙阈值采用源 CRS 单位；地理坐标系下使用正距离须显式设置 `allow_geographic(true)`。
- 覆盖操作先将筛选后的输入流式写入独占 GPKG 快照（遵循 `CPL_TMPDIR`）再交给原生算法；要素与顶点预算限制输入规模，不构成 GEOS 进程 RSS 硬上限。

## 6. 原生版本与能力门槛

| 能力 | GDAL 要求 | GEOS / 其他要求 |
| --- | --- | --- |
| 基础转换、处理、Info、PixelInfo、Build/ClearOverviews、Overlay、CheckGeometry | >= 3.7（构建与运行均需满足） | Overlay 与 CheckGeometry 需 GDAL 链接 GEOS；Overlay 需头文件与运行库主/次版本一致 |
| 含空格、逗号、引号的矢量字段投影 | >= 3.9 | — |
| `Calculate`、`Reclassify`、区域概览刷新 | >= 3.12 | `ExpressionDialect::MuParser` 需 GDAL 启用 muparser |
| `CheckCoverage`、`SimplifyCoverage` | >= 3.12 | GEOS >= 3.12 |
| `CleanCoverage` | >= 3.12 | GEOS >= 3.14 |
| GeoParquet 矢量导出 | >= 3.7 | GDAL Parquet 驱动 |

低版本构建仍保留高版本 Builder 类型，执行时可用 `error.is_unsupported()` 判断能力缺失。当前依赖的 `gdal 0.19` 绑定不兼容 GDAL 3.13.3 的 C API 变更；macOS 与 Parquet CI 固定使用 GDAL 3.12.2，详见 [TESTING.md](TESTING.md)。
