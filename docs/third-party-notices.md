# 第三方依赖与许可

项目自有源码受根目录 [LICENSE](../LICENSE) 的 All rights reserved 声明约束。该声明不改变各第三方依赖的原始版权与许可。

本项目通过 Cargo 引用第三方 Rust 包，通过系统环境链接 GDAL、PROJ、GEOS 等原生组件，不 vendoring 完整依赖源码或二进制。精确 Rust 依赖版本与校验和见 `Cargo.lock`；系统 GDAL 的可用驱动与原生依赖随运行环境变化。分发二进制构建产物前，须按实际链接依赖附带适用版权与许可文件。

## 关键上游依赖

- GDAL：<https://gdal.org/en/stable/license.html>
- gdal / gdal-sys Rust 绑定：<https://github.com/georust/gdal>
- rust-postgres：<https://github.com/sfackler/rust-postgres>
- deadpool：<https://github.com/deadpool-rs/deadpool>
- Tokio：<https://github.com/tokio-rs/tokio>
- DuckDB core / duckdb-rs（MIT，可选 `duckdb` feature）：<https://github.com/duckdb/duckdb>、<https://github.com/duckdb/duckdb-rs>
- Arrow Rust（Apache-2.0，可选 `duckdb` feature）：<https://github.com/apache/arrow-rs>
- DuckDB Spatial / httpfs 扩展（可选 `duckdb` feature）：<https://github.com/duckdb/duckdb-spatial>、<https://github.com/duckdb/duckdb-httpfs>

## DuckDB 原生扩展补丁

启用 `duckdb` feature 后，Cargo 从依赖源码编译 bundled DuckDB core、Parquet 与 JSON；本仓库不包含预编译扩展二进制。部署方须按 [原生扩展说明](../third_party/duckdb-spatial/README.md) 预置签名 Spatial 与官方 httpfs，并在分发时随附内嵌 GDAL、GEOS、PROJ、CURL、OpenSSL、SQLite 等 vcpkg 依赖的许可文件（位于 `vcpkg_installed/<triplet>/share/*/copyright`）。

`third_party/duckdb-spatial/` 包含以下固定版本的补丁及上游许可：

- **Spatial 扩展补丁**（基于 `a3dbcd1781ec26c3a1be9bd622be05b376d6f47a`）：遵循 [Spatial MIT 许可](../third_party/duckdb-spatial/LICENSE)。
- **DuckDB core 分配器补丁**（基于 v2.0.0 `5766c07b594e344320d13d5ad4f4681f2737f338`）：遵循 [DuckDB MIT 许可](../third_party/duckdb-spatial/DUCKDB-LICENSE.txt)。
- **GDAL 3.12.4 FlatGeobuf NULL 几何补丁**（Copyright (c) 2018–2020 Björn Harrtell，MIT）：附带固定版本 [GDAL 许可声明](../third_party/duckdb-spatial/GDAL-LICENSE.txt)。

## georust/gdal 代码片段归属

本仓库的 GDAL FFI 适配层包含改编自 [georust/gdal v0.19.0](https://github.com/georust/gdal/tree/v0.19.0) 的代码片段。仓库随附该版本的完整 [MIT 许可及版权声明](../third_party/georust-gdal/LICENSE.txt)（Copyright (c) 2014 Alex Morega；上游原文 Git blob `eaaee8606f2f7d38283151b49d4478c8f2702cda`）。

适用范围：

- `src/gdal_ext/vector/translate.rs`：options 包装、argv 转换及目标/句柄转换结构，改编自上游 `src/programs/raster/mdimtranslate.rs` 对应结构并补充边界检查。
- `src/gdal_ext/raster/utility.rs`：栅格 utility 的 options 与 argv 生命周期包装，沿用同一上游模式。
- `src/gdal_ext/ffi.rs`：路径与空指针错误辅助函数，对应上游 `src/utils.rs` 同类函数并修正了错误消息复制与重置顺序。

上述声明仅保留对应第三方片段的许可权利，不改变项目自有源码的根 `LICENSE`。
