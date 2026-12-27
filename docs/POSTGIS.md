# PostGIS 事务入库与元数据

`spatial_core::postgis` 提供基于 PostgreSQL COPY 协议的事务化矢量/栅格入库与数据库元数据查询。调用方负责提供 `deadpool_postgres::Pool`、匹配的 TLS connector 及 Tokio runtime；本模块不创建独立连接池、后台 runtime 或业务调度层。

从 spatial-core 0.3.0 起，`PostGisClient::from_pool` 接受 `deadpool-postgres` 0.15 的 `Pool`。直接构造连接池的调用方也需要使用 0.15。

## 1. 核心类型与职责

| 类型 | 职责 |
| --- | --- |
| `PostGisClient` | 包装调用方连接池与类型擦除后的 TLS 取消器；负责扩展能力检测与连接生命周期管理 |
| `TableName` / `ColumnName` | 构造期校验长度、空值与非法字符的 SQL 标识符，生成 SQL 时显式转义引用 |
| `postgis::vector::PostGisVectorWriter` | 矢量数据单事务导入，返回确认提交后的 `VectorWriteReport` |
| `postgis::raster::PostGisRasterWriter` | 栅格数据单事务导入（InDB / OutDB、Whole / Tiled），返回 `RasterWriteReport` |
| `VectorSource` / `RasterSource` | 输入路径、图层或子数据集与显式 `GdalOptions` 描述符，构造不做 I/O |
| `VectorSchema` / `RasterSchema` | 最终数据库表结构契约（列序、精确类型、几何/栅格元数据） |
| `WriteMode` / `WriteLimits` / `WriteControl` | 目标覆盖策略、内存与记录预算、取消 token 及同步进度回调 |
| `postgis::vector::read_metadata` / `postgis::raster::read_metadata` | 在只读事务 `ACCESS SHARE` 锁内读取一致快照下的表结构、计数与空间范围 |

## 2. 写入模式与目标约束

默认模式为 `WriteMode::Create`，避免未配置的调用覆盖既有表。

| `WriteMode` | 目标不存在 | 目标已存在 | 后果与约束 |
| --- | --- | --- | --- |
| `Create` | 建表并写入 | 返回错误 | 由目标 schema 定义全新表结构 |
| `ReplaceTable` | 建表并写入 | 同一事务内 `DROP TABLE ... RESTRICT` + `CREATE` + `COPY` | 重建表对象与 identity；不保留原表 OID、授权或依赖视图，拒绝级联删除 |
| `ReplaceRows` | 返回错误 | 校验结构后 `TRUNCATE TABLE ONLY ... CONTINUE IDENTITY RESTRICT` + `COPY` | 保留原表对象、授权、既有约束与 trigger，延续 identity 序列 |

- 仅支持普通独立表；明确拒绝视图、foreign table、分区父/子表、继承父/子表以及启用 RLS 的目标表。
- 为栅格表选择列名时，请避开 PostGIS 从约束文本中识别的分隔符和函数片段，例如 `a = b`、`temperature @ 2m`、`st_numbands(`。固定分块还需避开 `band= 1` 这类写法。为保证 `raster_columns` 可读，`Create` 和 `ReplaceTable` 遇到这类歧义会返回 `is_schema_mismatch()` 并回滚。`ReplaceRows` 保留已有约束。
- 默认要求目标 schema 已存在；自动创建 schema 需显式开启对应选项。本库不执行 `CREATE EXTENSION`，扩展与权限由部署环境准备。
- 扩展不必安装在 `public`：能力检查在本次已获取连接上定位 `postgis` / `postgis_raster` 所在 schema，事务内通过 `SET LOCAL search_path` 保证内部类型解析并在提交/回滚后恢复原会话设置。

## 3. 事务生命周期、并发与取消

单次导入在单个连接与单个事务中完成，按如下顺序执行：

1. 校验配置、标识符与预算。
2. 从连接池获取连接（支持 `max_size = 1`），完成冷池 DNS/TLS 建连。
3. 启动单个 blocking worker 打开 GDAL 输入、构建字段或波段计划，并通过握手在已有 worker 内完成数据库 SRID 定义比对（避免单 blocking 线程下产生等待环）。
4. `BEGIN`，按目标表获取事务级 advisory lock 串行化本库并发 writer，按 `WriteMode` 加表锁并校验/准备目标表。
5. 有界背压通道流式读取并执行 `COPY`；核对 producer 正常退出与 `COPY` 写入行数。
6. 执行 `SET CONSTRAINTS ALL IMMEDIATE`；新建表创建空间索引、栅格约束并校验 catalog；再次执行 `SET CONSTRAINTS ALL IMMEDIATE` 并逐行校验最终行数、栅格 header 及 `ANALYZE`。
7. 最后一次取消检查通过后发出 `COMMIT`，等待服务端确认后返回报告。

### 失败与取消契约

- **触发器语义**：`ReplaceRows` 允许既有 trigger 在表约束内改写属性或几何，报告中的空间范围反映最终落盘数据；若普通、延迟或 DDL event trigger 增删记录导致最终行数与导入行数不符，整次回滚。
- **提交确认**：只有返回 `Ok(Report)` 表示 `COMMIT` 已确认。`COMMIT` 发出后不再与取消 token 竞速；若中途断线或响应丢失，`error.is_outcome_unknown()` 返回 `true`。调用方必须先核对数据库状态，再决定是否重试。
- **协作取消**：取消时应触发 token 并继续 `await`。活跃 SQL 通过与连接池匹配的 TLS connector 发起取消请求；取消投递失败立即丢弃连接，不在繁忙连接上排队 `ROLLBACK`。取消投递与回滚各有 **5 秒** 上限，超时会保留主错误并丢弃连接，可用 `error.cleanup_error().is_some_and(PostGisError::is_cleanup_timeout)` 判断附加的超时错误。关闭连接不代表服务端已瞬时停止，原生 GDAL I/O 也不受此 5 秒上限约束。
- **Future Drop**：直接丢弃或 abort future 会通过 Drop guard 撤销排队中或运行中的 worker 并丢弃未确认连接，但无法同步等待原生 GDAL I/O 退出。
- **并发可见性**：`ReplaceTable` 整个导入期间持有排他锁；`ReplaceTable` 与 `ReplaceRows`（`TRUNCATE`）均受 PostgreSQL MVCC 限制，旧快照事务不保证看到完整旧版或新版。`read_metadata` 在 `REPEATABLE READ` 首次快照前先获取目标表 `ACCESS SHARE` 锁，避免混合不同 DDL 版本的表结构与数据。

## 4. 矢量数据契约

- `vector::read_metadata` 保留原始字段。`DatabaseColumn::identity_generation()` 将空字符串映射为 `None`，将 `a` 和 `d` 分别映射为 `IdentityGeneration::Always` 和 `ByDefault`，其他编码由 `Unknown(&str)` 原样借用。
- `VectorMetadata::declared_dimension()` 结合 `geometry_type` 的 Z/M 后缀和 `coordinate_dimension` 轴数返回 `CoordinateDimension`。即使表为空，也能区分同为三轴的 `PointZ`（XYZ）和 `PointM`（XYM）。无类型约束、声明缺失或两者冲突时返回 `None`。
- **表结构与传输**：通过 `COPY ... FORMAT binary` 写入；默认 `_id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY`，保留源字段顺序与大小写，名称冲突直接报错。可选文本 ID 游标索引默认关闭。
- **精确类型映射**：支持 `smallint`/`integer`/`bigint`、`real`/`double precision`、`numeric(p,s)`、`text`/`varchar`/`char`、`boolean`、`date`、`timestamp`/`timestamptz`、`json`/`jsonb` 与 `integer[]`（区分 `NULL` 与空数组）。
  - 文本转 `numeric` 不经过 `f64`，校验精度与标度；超长字符串在客户端拒绝，不依赖截断 cast。
  - 文本转 `real`/`double precision` 要求精确二进制可表示（如 `0.5` 可通过，`0.1` 或 `9007199254740993` 拒绝，须改用 `NUMERIC`）；原生 OGR Real 保留二进制值。
  - 拒绝直接读取原生 OGR `DateTime`（避免丢失小数秒或猜测时区）；可通过驱动打开选项（如 GeoJSON `DATE_AS_STRING=YES`）保留文本后显式映射 `Timestamp` / `TimestampTz`。
- **几何与 CRS**：支持 `Point`、`LineString`、`Polygon` 及对应 `Multi`（维度 `XY`/`XYZ`/`XYM`/`XYZM`）；不自动 `makevalid`、降维或跳过失败要素。目标 SRID 须对应数据库中一致的 EPSG 定义；无 authority 的有效源 WKT 支持显式重投影。
- **空输入与 ZIP**：默认 `EmptyInputPolicy::Reject`，显式允许且具备完整 `VectorSchema` 时可写入零行表；全 `EMPTY` 几何的 `extent` 为 `None`。ZIP 路径优先直接打开（支持明确成员 URI），仅在目录形态无法直接打开时回退递归查找唯一 Shapefile。

## 5. 栅格数据契约

- **存储与分块**：
  - `RasterStorage::InDb`（默认）保存完整像元；`RasterStorage::OutDb { server_path }` 写入外部引用，数据库服务器必须能从 `server_path` 读取同一持久文件。OutDB 重投影须由调用方先持久化重投影结果，不得引用临时 VRT。
  - `TileLayout::Tiled { width: 256, height: 256, overlap: 0 }`（默认）或 `TileLayout::Whole`；边缘 tile 默认裁短，不填充 NoData。
- **像元与几何边界**：支持 `UInt8`、`UInt16`、`Int16`、`UInt32`、`Int32`、`Float32`、`Float64`、多波段、NoData 与旋转/倾斜仿射。独立有效性 mask、非默认 scale/offset 及无仿射变换的 GCP/RPC 输入会触发 `error.is_unsupported()`，须先显式转换。
- **约束与校验**：通过 `COPY ... FORMAT text` 写入 RFC2 raster WKB，建 `GiST(ST_ConvexHull(rast))` 索引并按实际数据添加栅格约束（边缘裁块或含 overlap 时不添加固定分块/regular blocking 约束）。因 PostGIS catalog 可能舍入高精度的 scale/NoData，每次写入（含 `ReplaceRows`）均逐行从实际 raster header 精确核对 scale、skew、SRID、波段数、像元类型、NoData 与 InDB/OutDB 标记。
- **元数据**：`read_metadata` 支持异构栅格表；仅当整表具有唯一 SRID 时返回 `extent`，混合 SRID 或空表返回 `None`。

## 6. GDAL 配置、预算与错误分类

并行读取 VRT 和 GeoPackage 时，请检查 GDAL 链接的 SpatiaLite 版本。我们在 SpatiaLite 5.1.0 上复现了[关闭连接时清理全局 XML 状态](https://www.gaia-gis.it/fossil/libspatialite/tktview/855ef62a68b9ac6e500b54883707b2876c390c01)导致的进程崩溃。若无需 SpatiaLite 函数，请在同一进程里所有相关的 SQLite 和 GeoPackage 读写操作上设置 `SPATIALITE_LOAD=NO`，包括 VRT 引用的源。PostGIS 导入可通过 `VectorSource::gdal_options` 传入该选项。若依赖这些函数，请使用已修复的原生库，或将相关操作隔离到单独的进程。本库保留 GDAL 的默认加载策略。

- **显式 GDAL 配置**：入库路径不读取 CWD 下的 TOML。通过 `VectorSource::gdal_options` / `RasterSource::gdal_options` 传入 `GdalOptions`，在 blocking worker 线程内生效并自动恢复；`Debug` 输出隐藏配置值。未显式设置 HTTP 超时时，worker 默认应用 30 秒连接与请求超时。进程级配置可使用 `config::gdal::apply_gdal_options` 或 `load_config_file(path, override_env)`。
- **资源预算（`WriteLimits` 默认值）**：单条编码上限 64 MiB、通道排队上限 128 MiB、矢量最多 1 亿条、栅格最多 100 万 tile、锁等待超时 30 秒。预算约束库内排队内存，不构成进程 RSS 硬上限。

### 从错误枚举迁移

`PostGisError` 现为字段私有的结构体。原先对枚举变体的匹配请改用下表中的方法。导入 `spatial_core::control::SpatialError` 后，可通过 `category()` 统一分类，优先判断 `is_outcome_unknown()`，再处理取消和其他失败。主错误与清理失败可能同时存在。

| 原变体 | 现在的判断与上下文 |
| --- | --- |
| `InvalidInput` | `is_invalid_input()` 表示标识符、参数、CRS 或输入值无效 |
| `Unsupported` | `is_unsupported()` 表示字段、几何、像元、目标表或写入组合不受支持 |
| `SchemaMismatch` | `is_schema_mismatch()` 表示目标结构、最终行数或栅格头与约定不符 |
| `Source` | `is_source()` 表示读取或重投影失败。`record()` 在打开或规划阶段返回 `Some(0)`，读取要素或瓦片时从 `Some(1)` 开始 |
| `Database` | `is_database()` 表示数据库命令失败。`stage()` 返回执行阶段，`sqlstate()` 返回服务端提供的 SQLSTATE，缺失时为 `None` |
| `Pool` | `is_pool()` 表示获取连接失败 |
| `ResourceLimit` | `is_resource_limit()` 表示单条编码、排队字节或记录数超出预算 |
| `Cancelled` | `is_cancelled()` 表示提交前观察到协作取消 |
| `Worker` | `is_worker()` 表示读取线程异常退出 |
| `Cleanup` | `has_cleanup_failure()` 检查清理是否失败，`cleanup_error()` 返回最后附加的 PostGIS 清理错误 |
| `CancelDelivery` / `CleanupTimeout` | 在清理错误上调用 `is_cancel_delivery()` 或 `is_cleanup_timeout()`，分别判断取消投递失败或清理超时 |
| `CommitOutcomeUnknown` | `is_outcome_unknown()` 表示 `COMMIT` 的结果待核实，`stage()` 返回 `Some(WriteStage::Committing)` |

`primary()` 返回最初的操作错误。记录号、数据库阶段、SQLSTATE 和类型判断均针对主错误。连接池初始化 SQL 报错时，`is_pool()` 和 `sqlstate()` 可同时使用。每次附加清理失败时，`cleanup_error()` 只返回最新一项，`std::error::Error::source()` 保留上一层错误，便于追溯多次失败。

栅格重投影的原生错误可向下转型为 `spatial_core::operation::Error`，再用 `cleanup_errors()` 查看关闭失败。若读取失败是主错误，从 `error.primary().source()` 获取原因。若写入方在等待元数据时先观察到取消，随后关闭输出又失败，主错误仍是取消，读取线程的错误附在清理层，可用 `error.cleanup_error().and_then(std::error::Error::source)` 获取原因。

`Display` 和 `Debug` 提供摘要。`backtrace()` 返回创建错误时按 Rust 运行时设置捕获的调用栈。原始错误链可能包含数据路径、连接信息或原生诊断，请勿直接写入公共日志。
