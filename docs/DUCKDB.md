# DuckDB 矢量分析

`duckdb` 是可选 Cargo feature，默认构建不链接 DuckDB。该模块将嵌入式 DuckDB 用作矢量关系查询与空间分析引擎：通过独立 `Session` 读取本地、HTTP(S) 与 S3 数据源，提供 metadata 探测、临时 view 注册、参数化空间 SQL、Arrow 流式批次消费以及本地 GeoParquet 1.1 输出。

与库内其他模块的分工：

| 模块 | 职责 |
| --- | --- |
| `raster` / `vector`（GDAL） | 栅格处理、多格式转换、拓扑覆盖与 GDAL 专属算法 |
| `duckdb`（可选） | 跨文件、跨格式的矢量 SQL 查询、空间连接、几何计算与分组聚合 |
| `postgis` | PostgreSQL/PostGIS 事务入库与数据库元数据（当前可通过 GeoParquet 中间文件与 GDAL writer 组合；直接 Arrow → PostGIS 流式桥接尚未实现） |

后端由调用方显式选择，不提供自动选路或跨引擎统一 trait，避免隐式改变 CRS、空值、精度与失败语义。

## 1. 构建与扩展部署

```toml
[dependencies]
spatial-core = { path = "../spatial-core", features = ["duckdb"] }
duckdb = "=1.20000.2"
```

**从旧导入路径迁移**　使用参数或显式标注 Arrow 类型的项目需要添加上面的 `duckdb` 直接依赖。将 `spatial_core::duckdb::Value` 改为 `duckdb::types::Value`，将 `spatial_core::duckdb::arrow` 改为 `duckdb::arrow`。参数和批次沿用绑定提供的类型，无需转换。可运行的 [duckdb_vector 示例](../examples/duckdb_vector.rs) 演示了参数绑定和读取 Arrow 列。

Rust 绑定锁定 `duckdb = 1.20000.2`（bundled 引擎 **v2.0.0**，编译 core、Parquet 与 JSON）。多格式 GDAL 读取使用本仓库修补并签名的 `spatial` 扩展，解决原生 GDAL 错误吞噬、部分批次失败、`ST_Read_Meta` 打开选项一致、FlatGeobuf NULL 几何位图以及 Cargo 默认 Debug 宿主跨模块分配器计数问题。修订版本、补丁细节与许可见 [third_party/duckdb-spatial/README.md](../third_party/duckdb-spatial/README.md)。

构建脚本支持 macOS arm64（`osx_arm64`）与 Linux x86_64（`linux_amd64`），需要 Git、Python 3、C/C++ 编译器、CMake、Ninja、OpenSSL、pkg-config 及 vcpkg 平台工具：

```sh
# 开发/CI 使用临时密钥；生产环境使用受控构建系统保管的私钥
umask 077
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out /private/build/spatial-private.pem
bash scripts/native/build-duckdb-spatial.sh \
  /private/build/native /your/deployment/duckdb-extensions /private/build/spatial-private.pem

# 下载匹配平台的官方签名 httpfs（Linux x86_64 为 linux_amd64，Apple Silicon 为 osx_arm64）
platform=osx_arm64
curl --fail --location --retry 2 --max-time 180 \
  "https://extensions.duckdb.org/v2.0.0/${platform}/httpfs.duckdb_extension.gz" \
  -o /your/deployment/duckdb-extensions/httpfs.duckdb_extension.gz
gzip -d /your/deployment/duckdb-extensions/httpfs.duckdb_extension.gz

# 在最终部署路径执行一次预安装并验签
SPATIAL_CORE_DUCKDB_EXTENSION_DIR=/your/deployment/duckdb-extensions \
SPATIAL_CORE_DUCKDB_SPATIAL_PUBLIC_KEY=/your/trusted/spatial-public.pem \
  cargo run --locked --features duckdb --example duckdb_install
```

### 部署与签名规则

- 部署目录包含 `v2.0.0/<platform>/spatial.duckdb_extension`、`spatial-public.pem`、`spatial-build.json` 与官方签名的 `httpfs.duckdb_extension`。私钥不得进入部署目录。
- `duckdb_install` 从本地仓库将扩展安装至同目录的 `v2.0.0/<platform>/repositories/spatial_core/`，随后验签加载并校验补丁契约。安装缓存记录绝对路径，移动部署目录后须重新执行安装；上线后保持部署目录不可变，升级使用新目录并重启进程。
- `Session::open` 仅在私有临时目录绑定调用方显式提供的可信公钥，从稳定安装路径 `LOAD ... FROM spatial_core`；不联网安装扩展、不写用户默认扩展目录，始终保持 `allow_unsigned_extensions = false`。官方 `httpfs` 仍由 DuckDB 官方公钥校验。
- `spatial_public_key = None` 启用官方扩展兼容模式（要求部署目录根部放置官方 `spatial.duckdb_extension` 与 `httpfs.duckdb_extension`），仅可用于 Release 引擎的 GeoParquet 与空间 SQL；此时 `capabilities().gdal_read_supported` 为 `false`，`Reader::Gdal` 在 I/O 前拒绝。
- **Debug 宿主兼容性**：Cargo 默认 Debug 构建会启用 DuckDB 分配器计数断言，要求加载包含 `spatial_core_allocator_contract() = 1` 的签名扩展；缺少该契约的旧构件或官方扩展在 `Session::open` 时返回 `Unsupported`，避免触发原生 `SIGABRT`。Spatial 扩展本身必须保持 Release 编译；编译期明确拒绝扩展侧 `DEBUG` / `FORCE_DEBUG` 与宿主自定义 `DUCKDB_DEBUG_ALLOCATION` 指针追踪构建。

## 2. 基本调用与数据源

```rust,no_run
use duckdb::types::Value;
use spatial_core::duckdb::{Control, Reader, Session, SessionConfig, VectorSource};

fn analyze() -> spatial_core::duckdb::Result<()> {
    let mut config = SessionConfig::new("/opt/app/duckdb-extensions", "/var/tmp");
    config.spatial_public_key = Some(std::fs::read_to_string("/opt/app/trusted-spatial-public.pem")?);
    let mut session = Session::open(config)?;
    let control = Control {
        max_rows: Some(1_000_000),
        max_bytes: Some(512 * 1024 * 1024),
        ..Control::default()
    };
    let source = VectorSource::remote("s3://example-bucket/roads.parquet", Reader::GeoParquet);
    session.register("roads", &source, &control)?;
    let report = session
        .query(
            "SELECT road_id, geom FROM roads WHERE road_class = ?",
            [Value::Text("primary".into())],
        )
        .write_geoparquet("primary-roads.parquet", &control)?;
    println!("{} rows, {} bytes", report.rows, report.bytes);
    session.close()
}
```

支持的数据源形式：

```rust,ignore
VectorSource::local("roads.parquet", Reader::GeoParquet);
VectorSource::local("roads.gpkg", Reader::Gdal).layer("roads");
VectorSource::remote("s3://example-bucket/roads.fgb", Reader::Gdal);
VectorSource::remote("https://example.org/roads.geojson", Reader::Gdal);
VectorSource::remote("https://example.org/roads.parquet?signature=...", Reader::GeoParquet);
```

- **构造与探测**　构造 `VectorSource` 不做 I/O。`inspect` 与 `register` 读取 metadata 或绑定 schema，不强制全量扫描计算行数与范围。`register` 在事务中创建惰性临时 view，不覆盖同名关系。取消时回滚事务。若 `error.rollback_error()` 返回 `Some`，回滚未确认，调用方应关闭 `Session`。
- **格式与路径**：每次登记一个具体文件或数据集，拒绝本地与 S3 路径中的 glob 字符，拒绝非 UTF-8 本地路径，HTTP 查询参数原样保留。`Reader::Gdal` 覆盖 Spatial 内置 GDAL 驱动（GeoJSON、FlatGeobuf、GeoPackage、Shapefile、KML、GML、CSV 等），其驱动列表独立于系统 GDAL，可通过 `session.capabilities()` 查询。多图层必须按精确名称指定 `layer`；Shapefile 等多文件格式需通过 `sibling_files` 保证旁文件可达；压缩/目录型数据集由调用方显式暂存。
- **列名归一化**：GDAL 空列名先按绑定层规则填充为 `C<0-based-index>`，再按 Arrow 字段顺序做大小写不敏感去重，冲突列追加 `_N` 后缀。仅真正的几何列获得默认 `geom` 别名，普通 `wkb_geometry` 属性保留原名与原值；通过 `VectorMetadata.geometry_columns` 获取实际几何列名。

## 3. 凭据与网络安全

```rust,ignore
session.add_s3_secret(S3Secret {
    scope: "s3://example-bucket/prefix/".into(),
    key_id,
    secret,
    session_token: None,
    region: "us-east-1".into(),
    endpoint: Some("s3.example.org".into()), // 不含 scheme
    path_style: true,
    use_ssl: true,
})?;
session.add_http_secret(HttpSecret {
    scope: "https://example.org/private/".into(),
    headers: vec![("Authorization".into(), bearer_token)],
})?;
```

- 每个 `Session` 独占 DuckDB instance 与连接，secret 使用临时 `IN connection` 存储并隔离临时/spill 目录；关闭持久 secret 读取与自动凭据链，不继承系统 GDAL 的 AWS/HTTP 配置，保持 TLS 证书校验开启。
- `scope` 仅用于凭据匹配，不构成访问控制。要求非空 ASCII host/bucket（国际域名先转 punycode），拒绝 userinfo；仅含 authority 的 scope 自动补 `/`，防止匹配相邻端口或前缀主机/bucket。
- **重定向限制**：当前 `httpfs` 跟随重定向且无公开关闭选项，跨源重定向会转发自定义 HTTP header 与 S3 session token。因此创建 secret 前明确拒绝自定义 header（仅允许单个 `Authorization` 头）和 `Some(session_token)`；临时授权请由调用方生成预签名 HTTPS URL。
- **脱敏**：`VectorSource` 与原生错误的 `Display`/`Debug` 不输出 URL 或 SQL；`Error::sensitive_diagnostic()` 仅面向可信排障者。创建 secret 失败时直接丢弃原生诊断，防止密钥泄漏。

## 4. SQL 与数据契约

`session.query(sql, params)` 是面向可信调用方的参数化 SELECT 接口（支持 CTE），并非不可信 SQL 沙箱。值通过 `Value` 绑定；关系名与路径由库集中转义引用。

| 常见操作 | SQL 形态 | 语义要点 |
| --- | --- | --- |
| 筛选 | `WHERE class = ?` | 参数绑定，不保证输出行序 |
| 重投影 | `ST_Transform(geom, 'EPSG:...')` | 需明确输入 CRS；Session 固定 `geometry_always_xy = true` |
| 缓冲区 | `ST_Buffer(geom, ?)` | 平面距离使用源坐标单位；米制计算需先投至合适投影 |
| 裁剪 | `JOIN ... ON ST_Intersects(...)` + `ST_Intersection` | 重叠掩膜可产生多行 |
| 空间连接 | `JOIN/LEFT JOIN ... ON ST_Intersects/Within(...)` | `Intersects` 包含边界；保留一对多/多对多 |
| 融合 | `GROUP BY ...` + `ST_Union_Agg(geom)` | 非分组属性需显式聚合；不等于保留双侧属性的 GIS Union Overlay |

### 类型、CRS 与 GeoParquet 1.1 规则

- **CRS 与维度**：几何列的 Arrow metadata 携带 PROJJSON，`VectorMetadata` 列出全部顶层几何列与 CRS（未知为 `None`）。不自动修复几何、降维或重投影；跨来源查询无事务快照，文件在作业期间须保持不变。
- **GeoParquet 读取**：支持 GeoParquet 1.x WKB；拒绝原生 Parquet `GEOMETRY`/`GEOGRAPHY` 逻辑注解（避免与 `geo` metadata 冲突）、未验收的 native encoding、spherical edges、坐标 epoch 与 M 维度声明。缺少 `geo` metadata 的普通 Parquet 不视为 GeoParquet。
- **类型拒绝策略**：
  - 递归拒绝嵌套字段（List/Struct/Map 等）中的几何列；普通嵌套属性保留。
  - 在 schema、批次消费与文件输出三个入口递归拒绝 `TIMETZ`（Arrow 会丢弃时区偏移）以及 `HUGEINT`/`UHUGEINT`（`Decimal128(38,0)` 无法覆盖完整取值范围；可在 SQL 中显式转为 `VARCHAR` 或 `DECIMAL(38,0)`）。
  - 在文件输出入口递归拒绝 `INTERVAL`（Parquet 编码截断微秒到毫秒）；Arrow 流式消费仍保留微秒。
- **GeoParquet 写入**：输出标准 **GeoParquet 1.1 WKB**，使用原生 Parquet COPY + `ST_AsWKB` + 显式 `KV_METADATA.geo`（保留所有顶层几何列，未知 CRS 写为 JSON `null`，`geometry_types: []`，省略 bbox，避免 DuckDB 2.0 自动 V1 metadata 遗漏未知 CRS 或全 NULL 几何列）。写入拒绝 M 坐标。
- **原子发布保护**　输出先写入同文件系统临时目录，关闭并回读核对 schema/类型/CRS 后，通过 hard link 原子发布到新路径，拒绝覆盖已有文件、软链接或硬链接。目标文件系统须支持 hard link。若 `error.is_published_cleanup()` 为真，目标文件已发布，只有临时目录清理失败，请勿直接重试写入。

## 5. 流式消费、取消与资源预算

```rust,ignore
use duckdb::arrow::record_batch::RecordBatch;
use spatial_core::duckdb::Error;

let report = session
    .query("SELECT id, geom FROM roads", [])
    .for_each_batch(&control, |batch: RecordBatch| {
        consume(batch).map_err(Error::consumer)
    })?;
```

- 流式消费基于 `Statement::stream_arrow`，不提前物化全量结果，零行结果仍返回 schema。仅最终返回 `Ok` 表示整条查询完成，调用方已消费的前缀不会自动回滚。回调返回错误立即中止，回调 panic 在 Rust 边界安全展开并清理监听。
- `Session` 在调用方的 blocking 线程同步执行，一次一条活跃查询。带 `Cancellation` token 的操作通过受控监听线程触发 `InterruptHandle`，任务结束前停止并 join 监听线程再复用连接；原生网络或驱动 I/O 不保证硬实时中断。
- `SessionConfig` 默认使用 2 个线程、512 MiB 缓冲池和 1 GiB 临时磁盘空间。HTTP 超时默认为 30 秒，重试 2 次。`memory_limit_bytes` 只约束缓冲池，进程的实际内存占用可能更高。
- `Control::max_bytes` 在流式查询中累计 Arrow 缓冲区字节数，在写文件时检查编码后的文件大小。
- 写文件时，`max_rows` 限制查询结果行数。外层查询最多向 `COPY` 提供预算加一行，超限时返回 `ErrorCategory::ResourceLimit` 类错误，不发布截断文件。聚合、排序或空间连接可能扫描全部输入，即使最终只写一行。

## 6. 错误处理迁移

`spatial_core::duckdb::Error` 改为字段私有的结构体。原来匹配枚举变体的代码可导入 `spatial_core::control::{ErrorCategory, SpatialError}`，用 `error.category()` 判断主错误类型，再按需检查以下信息。

| 处理场景 | 调用方式 |
| --- | --- |
| 判断失败类型 | `is_invalid_input()`、`is_unsupported()` 和 `is_resource_limit()` 分别判断输入错误、能力不支持和超限。`is_engine()` 和 `is_io()` 区分引擎与文件系统失败。 |
| 主错误与回溯 | `primary()` 穿过清理、回滚错误返回最初的错误。`backtrace()` 读取当前错误创建时的回溯，启用 `RUST_LIB_BACKTRACE=1` 后可通过 `primary().backtrace()` 查看原始失败位置。 |
| 引擎执行失败 | `stage()` 提供主错误的执行阶段。`sensitive_diagnostic()` 可能含有 SQL、路径或签名 URL，仅供可信排障人员使用。 |
| 批次消费失败 | 将 `Error::Consumer(Box::new(e))` 改为 `Error::consumer(e)`。用 `is_consumer()` 判断，再通过 `std::error::Error::source(error.primary())` 获取原始原因。批次回调同时触发取消时，保留消费错误。 |
| 发布或关闭后清理失败 | `is_published_cleanup()` 表示目标文件已发布。`is_scratch_cleanup()` 表示引擎已关闭但会话临时目录未能移除。`cleanup_error()` 返回文件系统错误。 |
| 操作失败后清理或回滚也失败 | `has_cleanup_failure()` 标记附加失败。`cleanup_error()` 和 `rollback_error()` 分别保留清理、回滚原因。回滚未确认时 `is_outcome_unknown()` 返回 `true`，即使主错误是取消也应关闭会话。 |

`Display` 和 `Debug` 省略原生诊断及回调和文件系统的错误详情。若自行遍历错误链，记录前应检查回调和文件系统提供的内容是否包含敏感信息。

构建验证与测试方式见 [TESTING.md](TESTING.md)。
