# 清理本机 Docker

开发工具插件可通过 Docker Engine / Docker Desktop 的本机接口清理对象，支持 Linux、Windows、macOS 桌面。Android/iOS 不支持。先检查原生工具和所需子命令，只有接口可用时才枚举对象；缺 Docker 不扫描，缺 Buildx 只影响构建缓存。已安装但 daemon 不可达、权限不足、接口版本不兼容或选中远程端点时显示具体原因，不请求提权运行用户 Docker 命令。

建议先检查构建缓存与悬空镜像。清理构建缓存会增加后续构建与下载开销；悬空镜像必须未被任何容器引用。有标签的未使用镜像、已停止容器是另外两项手动可选能力：前者可能是离线保留镜像，后者包含可能尚未另存的数据和日志。

| Handler | 范围 | 默认选择 |
| --- | --- | --- |
| `builtin.developer-tools/docker-build-cache` | 本机 Engine 默认 Buildx 构建器中未在使用的缓存记录；不含自定义或远程 builder | 可选，可由显式 `recommend.enabled=true` 推荐 |
| `builtin.developer-tools/docker-dangling-images` | 未被任何容器引用的悬空镜像 | 可选，可由显式 `recommend.enabled=true` 推荐 |
| `builtin.developer-tools/docker-unused-images` | 未被任何容器引用的有标签镜像 | 始终手动可选 |
| `builtin.developer-tools/docker-stopped-containers` | exited、created、dead 状态的容器及其可写层 | 始终手动可选 |

```toml
[modules.docker]
name = "本机 Docker"
[modules.docker.tasks.build-cache]
name = "Docker 构建缓存"
handler = "builtin.developer-tools/docker-build-cache"
platforms = ["linux", "windows", "macos"]
[modules.docker.tasks.build-cache.recommend]
enabled = false
```

Docker 的 `options` 为空，不接受路径、shell、任意命令、builder 或提权配置；`recommend` 支持 `enabled`（默认 `false`），以及可选的 `older-than`、`min-size` 条件。保存 Recipe 定义未来扫描范围；每次执行仍只作用于本次扫描并确认的完整对象 ID，不包含确认后新增对象。

每次扫描固定本机端点与 Engine ID，清理前重新检查两者及对象资格。仅接受本机 `unix://` socket 或 Windows `npipe:////./pipe/`；拒绝 TCP、SSH 及远程 named pipe，即使 TCP 地址写作 localhost。不会切换 context、启动 daemon/builder 或操作远程机器。需要切换本机 context 时由用户在 Docker 中完成，然后重新扫描。

清理使用精确 ID 的官方接口。镜像和容器不使用强制删除；镜像保留未选中的父镜像，运行容器不会被停止。Buildx 使用锚定 ID 过滤；不调用无范围 `system prune`。数据卷、bind mount、Docker 存储目录和 Docker Desktop 虚拟磁盘不属于清理范围。Docker 自身因依赖、并发状态或多标签拒绝删除时，保留失败/不确定结果，重新扫描后再决定。

扫描后、实际清理前已消失的选中对象会复核为“已不存在”，按幂等成功处理，本次处理量记为 0；同一批前序清理已移除的对象也不重复计量。对象只是变为使用中或受保护时仍报告状态变化，不当作已删除。查询失败或返回格式不完整时不能确认对象消失。

镜像大小和容器可写层大小取自 Docker 的整数字节字段。Buildx 输出四舍五入的 kB/MB/GB 时保留内容大小估算。共享层不可简单相加为可释放空间，Docker Desktop 虚拟磁盘也未必立即缩小。扫描优先取镜像独占大小，缺失时由同条记录的总大小减去共享大小估算。共享构建缓存只移除引用，独占层按 0 B 计；缺少共享标记或大小时按同一 Engine 和对象 ID 补读。仍无法计量的项目不计入已知字节，实际释放量以清理后为准；已确认处理的内容大小另行统计。清理成功状态来自对象实际消失的复核。

API 调用者可用 `probe_system_capabilities` 获取可用能力及已安装接口的诊断，`issue` 不为空的结果不可签发清理来源。原有 `discover_system_capabilities` 继续只返回可用任务。App 把诊断作为不可执行的 inventory 提示；检查已知失败项仅返回诊断，不枚举对象或创建方案任务。

构建缓存按最多 32 个已选 ID 合并只读核查，共用一次接口能力探测。先处理无依赖的缓存，再检查父层。仍被其他记录引用的缓存会保留并说明原因。每条删除命令只含一个精确 ID，收到并记录结果后才处理下一条。请求发出前的查询超时与请求发出后的未确认结果分别报告；结果无法核实时停止后续删除。

每条删除前后仍核验本地引擎身份，只从有大小和时限约束的本地 Engine API 响应中读取 ID。处理依赖链时，删除后的完整盘点同时作为下一轮检查的依据，不再为同一个父层重复读取列表。

删除已选镜像或已停止的容器前，只对当前选中的 ID 做详细检查；仍会核对运行中和已停止容器的镜像引用，删除后单独核对对象是否消失。

## 大小与时间条件

通过 Docker 原生结构化命令接口读取容量和时间。`1.5GB` 等四舍五入数值保留为内容大小估算，不保证主机或虚拟磁盘释放等量空间。`recommend.older-than` 与 `recommend.min-size` 和文件系统任务使用相同条件格式，同时配置时必须同时满足。构建缓存使用 Engine 磁盘统计提供的绝对最后使用时间，仅从未使用过的记录可取创建时间；镜像使用创建时间；容器使用最后停止时间，从未运行时使用创建时间。缺少必要大小或时间时不推荐；有标签镜像与已停止容器仍需手动选择。不会把“几个月前”等相对描述当作准确时间。用户取消、超时与 Docker 缺失或 Engine 无法访问分别报告。
