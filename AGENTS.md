# spatial-core 开发约定

本项目是 Rust GIS 基础库 crate。开发前先阅读 [README](README.md) 及对应模块文档：[GDAL](docs/GDAL.md)、[PostGIS](docs/POSTGIS.md)、[DuckDB](docs/DUCKDB.md)。

## 职责边界

- 本库仅提供 GIS 数据读取、格式转换、栅格/矢量处理与分析、元数据查询、PostGIS 事务写入与可选 DuckDB 矢量分析。
- 算子注册表、HTTP/RPC 接口、Temporal、租户鉴权、任务状态与 DAG 编排不属于本库。

## 代码与测试规范

- Rust 文件统一使用 `snake_case`。
- 私有单元测试放在对应源码的 `#[cfg(test)] mod tests` 中；独立集成测试须镜像 `src/` 路径，同一源码文件最多对应一份独立测试文件。
- GDAL 配置必须显式传入或通过配置 API 初始化，禁止隐式读取当前工作目录下的 TOML。
- 修改后运行 `bash scripts/ci/check.sh`；PostGIS 变更须在专用可丢弃数据库运行 `bash scripts/ci/test-postgis.sh`；DuckDB 变更须运行 `bash scripts/ci/test-duckdb.sh`（详见 [测试指南](docs/TESTING.md)）。缺失环境、被 ignore 的测试和未执行项不得计为通过。
- 保留根目录 `LICENSE` 和 [第三方归属声明](docs/third-party-notices.md)。未经明确授权不得修改 `Cargo.toml` 的 `publish` 设置、仓库归属或许可。
- 不依赖用户级 Cargo 配置或预存构建产物掩盖独立构建问题。
