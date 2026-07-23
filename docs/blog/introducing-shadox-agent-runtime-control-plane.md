# Shadox：面向 AI Agent 的可观测、可回退命令执行控制层

> Agent frameworks orchestrate intent. Shadox manages command side effects.

![shadox architecture](../assets/architecture.svg)

## 摘要

AI Agent 正在从“回答问题”走向“直接操作真实工程环境”：修改代码、运行测试、生成文件、执行迁移脚本、调用 CLI、整理仓库、提交补丁。这个变化让一个长期被低估的问题浮出水面：**Agent 不只是需要 tool calling，它还需要可靠地管理 tool execution 带来的副作用。**

当一个 agent 执行了：

```bash
cargo test
npm run format
python scripts/migrate.py
terraform plan
sed -i ...
```

我们真正关心的不只是命令的 stdout/stderr，而是：

- 它改了哪些文件？
- 改动是否可以被结构化审计？
- 如果命令失败，工作区是否已经被污染？
- Agent 能否回到执行前的状态？
- 是否可以把失败后的中间状态 materialize 到另一个目录里做分析？
- 是否可以给 agent 一个稳定的 JSON summary，而不是让它从日志里猜？
- 如果用户已经有 Docker、VM、remote runner 或 CI 沙箱，如何在不绑定具体 provider 的情况下继续获得观测和恢复能力？

`shadox` 就是为这个位置设计的开源项目：它不是 agent framework，不是 container runtime，也不承诺自己是 hardened security boundary。它的定位是 **agent runtime control plane**，位于 agent framework 和真实执行环境之间，把一次命令执行变成一个可观测、可解释、可回退、可审计的 **command transaction**。

一句话：

> Shadox turns risky agent commands into observable and reversible transactions.

## 1. 业务场景：Agent 进入真实工程环境之后，副作用变成核心问题

过去的 LLM 应用大多停留在信息处理层：检索、总结、问答、生成一段代码。今天的 agent 已经越来越多地进入工程系统内部，开始直接执行命令和修改文件。

典型场景包括：

### 1.1 代码修复 Agent

用户给出一个 bug，agent 会：

1. 搜索代码；
2. 修改源文件；
3. 运行测试；
4. 根据失败日志继续修改；
5. 最后产出 patch。

这里的风险不是“测试失败”本身，而是测试失败之前 agent 可能已经生成了临时文件、覆盖了配置、执行了格式化、改坏了 fixture，甚至运行了部分迁移脚本。没有一个 transaction boundary，agent 只能依赖 Git diff 或人工检查来恢复现场。

### 1.2 CI / 自动修复 Bot

在 GitHub Actions 或内部 CI 里，agent 可能自动修复 lint、format、snapshot、schema 变更。我们希望它能自己尝试，但又不希望失败尝试污染 workspace。

理想状态是：

- 成功：commit accepted changes；
- 失败：rollback workspace；
- 仍然保留失败期间的 trace、summary 和可 materialize 的失败态，方便审计。

### 1.3 IDE Agent / 本地开发助手

IDE agent 经常需要执行格式化、测试、代码生成、依赖安装。用户希望 agent 更主动，但也希望它“不把我的工作区弄乱”。

这要求 agent 不只是能运行 shell，而是要能回答：

- 这个命令的 effect set 是什么？
- 我能不能先试一下，失败就回滚？
- 我能不能把失败态放到一个单独目录里查看？

### 1.4 数据、配置和迁移脚本

很多 agent 不只是写代码，还会改 YAML、TOML、SQL migration、schema、生成配置。这里 diff 可能跨多个文件，而且失败后恢复成本更高。仅仅有 shell output 不够，agent 需要一个结构化的执行账本。

## 2. 当前解决方案：框架、工具协议、沙箱都很重要，但缺了 command transaction layer

Agent 生态已经在快速成熟。不同项目解决了不同层的问题。

### 2.1 Agent framework 解决“如何编排意图”

LangGraph 官方将其定位在 agent orchestration 所需的基础能力上，例如 durable execution、streaming、human-in-the-loop 等[^langgraph-overview]。这类框架擅长表达 agent workflow：状态如何流转、节点如何重试、何时等待人工确认、如何保存长期/短期状态。

这非常关键，但它不是命令副作用管理层。LangGraph 可以决定“下一步运行测试”，但测试命令在 workspace 中改了什么、失败后如何恢复、如何把执行结果变成稳定 transaction record，仍需要一个更靠近执行环境的层来处理。

### 2.2 Code executor 解决“如何执行代码”

AutoGen 的 code executor 让 agent 不只是聊天，还能与环境交互、执行计算和动作[^autogen-code-executors]。其 command line code executor 代表了一类常见模式：把代码块保存成文件，然后在新进程中执行[^autogen-cli-executor]。

这解决了“能不能执行”的问题，但通常没有把一次执行抽象成 workspace transaction。命令失败后，executor 可以返回日志，却不一定知道：

- 哪些文件被修改；
- 哪些文件是新生成的；
- 是否已经回滚；
- 是否可以 replay 到某个事件边界；
- 是否可以 materialize 历史状态。

### 2.3 MCP 解决“如何标准化暴露工具”

MCP 是连接 AI application 和外部 systems/tools/workflows 的开放标准[^mcp-intro]。MCP tools 允许 server 暴露可被模型调用的能力，每个 tool 有名称和 schema metadata[^mcp-tools]。OpenAI Agents SDK 也已经支持多种 MCP server 类型，包括 hosted MCP、Streamable HTTP 和 stdio MCP[^openai-agents-mcp]。

MCP 很适合成为 shadox 的一个 distribution surface：把 `shadox.run`、`shadox.fs_status`、`shadox.fs_rollback` 等能力暴露成 tools。但 MCP 本身不是 workspace recovery engine，也不负责定义命令执行之后的文件系统状态恢复语义。

### 2.4 Container / VM / sandbox 解决“如何隔离环境”

Docker、Podman、gVisor、Firecracker、VM、remote runner、企业内部 sandbox 都可以提供隔离能力。我们认为这些能力应该由用户或部署环境选择，而不是由 shadox 重新实现或逐一适配。

原因很简单：一旦 shadox 引入 `--isolation docker`、`--isolation firecracker` 这样的 provider-specific CLI，它就会被迫进入另一个复杂赛道：镜像、volume、UID/GID、network、resource limits、cleanup、runtime error taxonomy、provider version matrix、兼容性测试。这不是 shadox 的核心价值。

Shadox 的边界更窄，也更通用：

> 外部隔离由调用方提供；shadox 管理命令副作用。

## 3. 痛点问题：Agent 真正缺的是“执行副作用的数据库化管理”

如果把 agent 的一次命令执行看成数据库事务，今天很多系统缺少的是下面这些能力。

### 3.1 缺少稳定的 transaction record

stdout/stderr 是给人看的，不是给 agent 做控制决策的。Agent 需要的是：

```json
{
  "failure": { "kind": "exit_non_zero" },
  "fs": {
    "checkpoint_before": "ckpt_...",
    "checkpoint_after": "ckpt_...",
    "changed_files": 2,
    "rolled_back": true
  }
}
```

这类 summary 才能支持下一步自动决策。

### 3.2 缺少失败后的自动恢复

命令失败并不等于 workspace 没变。格式化器、代码生成器、测试 snapshot、迁移脚本都可能在失败前写入文件。如果 agent 不能自动 rollback，它就需要自己推断 inverse patch，这对 LLM 来说非常脆弱。

### 3.3 缺少可审计的 redo log

Git diff 只能回答“现在和之前有什么不同”，但 agent 还需要知道一次 run 的变化边界。Shadox 将 run_id、checkpoint、diff、journal 关联起来，让每次执行都有可追踪的 redo 记录。

### 3.4 缺少 time-travel view

很多时候我们不想把 live workspace 回滚，只想把某个历史状态 materialize 到单独目录里比较。传统 shell executor 很少提供这种能力。

### 3.5 安全和恢复被混在一起

很多系统把“安全沙箱”和“执行控制”混在一起讨论。Shadox 刻意拆开：

- hardened isolation：由调用方的 trusted boundary 提供；
- execution control：由 shadox 提供；
- agent orchestration：由 LangGraph、OpenAI Agents SDK、AutoGen、IDE agent 或自研框架提供。

这种拆分让 shadox 不需要绑定任何 provider，也不会和成熟 sandbox/container runtime 正面竞争。

## 4. Shadox 的理念：Agent Execution Control Plane

Shadox 的核心理念可以概括为三句话：

1. **Agent remains the planner.**
2. **Frameworks orchestrate intent.**
3. **Shadox manages command side effects.**

在系统栈中，它的位置是：

```text
Agent / Planner
  -> Agent framework
  -> shadox command transaction
  -> local shell / WSL / CI / container / VM / remote environment
```

Shadox 不试图接管 agent 的 planning，也不试图成为 Docker 的替代品。它只专注一个问题：**把命令执行变成 agent 能理解、能恢复、能审计的 transaction。**

这也是为什么 shadox 提供的是这些能力：

- `shadox agent-guide --format markdown`
- `shadox capabilities --format json`
- `shadox explain`
- `shadox run`
- `shadox fs status`
- `shadox fs diff`
- `shadox fs rollback`
- `shadox fs materialize`
- `shadox fs replay`
- `shadox fs op-replay`
- `shadox fs op-restore`

它们共同构成一个 agent-facing execution contract。

## 5. Shadox 的创新点

### 5.1 Command transaction：把 shell 命令升级成可恢复事务

一次 `shadox run --versioned-workspace . -- <command>` 会变成：

1. 执行前 checkpoint；
2. 执行命令并捕获 trace；
3. 执行后 checkpoint；
4. diff 两个 checkpoint；
5. 写入 journal；
6. 根据策略 rollback 或 commit；
7. 输出 summary。

这使得 agent 可以不再“盲跑 shell”。

### 5.2 Summary-first：让 agent 读结构化结果，而不是猜日志

Shadox 的 `summary.json` 直接包含：

- `exit_code`
- `signal`
- `timed_out`
- `failure.kind`
- `failure.evidence`
- resource usage
- stdout/stderr tail
- diagnostic hints
- `fs.checkpoint_before`
- `fs.checkpoint_after`
- `fs.changed_files`
- `fs.changes`
- `fs.rolled_back`
- `fs.committed`

Agent 可以把它当作 command transaction record。

### 5.3 Versioned Workspace：checkpoint + redo，而不是 inverse patch

很多 rollback 方案会尝试生成 undo patch。Shadox 选择了更简单、更稳的方向：

> 不做 undo log；只从 checkpoint 往前 replay。

这类似数据库和 lakehouse 系统里常见的 redo 思路。对于 agent 场景，最重要的是可恢复性和可解释性，而不是让 LLM 自己推断如何撤销每一步。

### 5.4 Provider-neutral：不绑定 Docker，也不绑定某个 agent 框架

Shadox 不提供 `--isolation docker` 这种 provider-specific CLI。它的组合面是普通命令和共享 workspace。

如果用户想要 hardened isolation，可以：

- 在 trusted container/VM/remote runner 内运行 shadox；
- 或让 shadox 执行已经被外部 boundary 包装过的命令；
- 或在本地开发工作流里使用内置 Linux enforcement layer。

无论外层环境是什么，shadox 都提供同样的 trace、summary 和 recovery contract。

### 5.5 Agent self-discovery：工具自己告诉 agent 怎么用

Shadox 不依赖 `.codex/skills` 这类 vendor-specific 机制。它提供通用 CLI discovery：

```bash
shadox agent-guide --format markdown
shadox capabilities --format json
```

这对真实 agent 生态更重要：不同框架、IDE、CI bot、自研 agent 都可以通过 shell 或 MCP 读取同一个 contract。

## 6. 技术细节和实现原理

### 6.1 执行生命周期

一次典型运行如下：

```bash
shadox run \
  --profile workspace-write \
  --allow-write . \
  --versioned-workspace . \
  --rollback-on-failure \
  --summary .shadox/last-summary.json \
  --trace .shadox/last-trace.jsonl \
  -- cargo test
```

执行路径：

```text
parse CLI/config
  -> compute effective policy
  -> create run_id
  -> create checkpoint_before
  -> spawn child process
  -> stream stdout/stderr into trace events
  -> collect process/resource result
  -> create checkpoint_after
  -> diff checkpoints
  -> write journal
  -> rollback or commit
  -> write summary.json
```

### 6.2 Trace event schema

Shadox 的 trace 是 JSONL，每行一个 event，便于 agent streaming consumption：

```json
{
  "schema_version": 1,
  "shadox_version": "0.1.0",
  "profile": "agent-default",
  "profile_version": 1,
  "ts": 1790000000000,
  "seq": 1,
  "run_id": "00000000-0000-0000-0000-000000000000",
  "kind": "process.spawn",
  "pid": 1234,
  "level": "info",
  "data": {}
}
```

当前事件包括：

- `run.start`
- `sandbox.policy`
- `sandbox.degraded`
- `process.spawn`
- `proc.sample`
- `stdout.chunk`
- `stderr.chunk`
- `sandbox.denied`
- `observer.finding`
- `process.exit`
- `run.summary`
- `fs.checkpoint`
- `fs.diff`
- `fs.rollback`
- `fs.commit`

这里的 `sandbox.*` 是历史协议命名，表示内置 native Linux enforcement layer 的事件，不代表 shadox 自身承诺 hardened isolation。

### 6.3 Summary schema

`summary.json` 是 agent 最应该读取的文件。它不像 stdout 那样为人类展示，而是为了后续决策。

典型字段：

```json
{
  "schema_version": 1,
  "run_id": "...",
  "exit_code": 7,
  "timed_out": false,
  "failure": {
    "kind": "exit_non_zero",
    "confidence": "high"
  },
  "fs": {
    "checkpoint_before": "ckpt_...",
    "checkpoint_after": "ckpt_...",
    "changed_files": 2,
    "committed": false,
    "rolled_back": true
  }
}
```

Agent 的规则很简单：

- 不要从 stdout 猜状态；
- 先读 summary；
- 如果 `fs.rolled_back=true`，live workspace 已经恢复；
- 如果需要查看失败态，用 `materialize` 或 `replay`；
- 如果成功结果应该成为 baseline，用 `commit` 或 `--commit-on-success`。

### 6.4 Versioned workspace 存储布局

Shadox 在 workspace 下维护 `.shadox/fs`：

```text
.shadox/fs/
  objects/
    <sha256>
  checkpoints/
    ckpt_<uuid>.json
  journals/
    <run_id>.jsonl
    compacted/
      <run_id>.jsonl
  operation-journals/
    <run_id>.jsonl
    compacted/
      <run_id>.jsonl
  refs/
    head
```

文件内容以 SHA-256 做 content-addressed storage。checkpoint manifest 记录相对路径、文件大小、hash、object id、readonly 等信息。

设计上刻意跳过：

- `.git`
- `.shadox`
- `target`
- `node_modules`

这避免把 VCS、内部元数据和大型构建产物纳入默认 transaction。

### 6.5 Diff 和 rename 检测

Shadox 比较 `checkpoint_before` 和 `checkpoint_after`，生成结构化 changes：

- added
- modified
- deleted
- renamed
- type changes

当一个路径消失，另一个路径出现，且 size 和 SHA-256 相同，V1 会把它识别为 `renamed`，这比单纯的 delete + add 更适合 agent 解释。

### 6.6 Rollback：恢复到 checkpoint，而不是让模型写反向 patch

当 `--rollback-on-failure` 开启且命令失败：

```text
live workspace = materialize(checkpoint_before)
```

这有两个好处：

1. deterministic：恢复由 shadox 的 checkpoint store 完成；
2. agent-friendly：LLM 不需要推断如何撤销文件操作。

### 6.7 Replay 和 materialize：把历史状态变成可检查目录

Shadox 支持：

```bash
shadox fs materialize <checkpoint> ./historical-view --workspace .
shadox fs replay <run_id> ./replayed-view --workspace . --until-seq 3
shadox fs replay <run_id> ./as-of-view --workspace . --until-ts 1790000000000
```

这让 agent 可以检查历史状态，而不改变 live workspace。

### 6.8 Operation-level redo：面向更细粒度 time travel 的 V2 foundation

V1 主要是 command-boundary diff。Shadox 也已经有 operation-level journal foundation：

- `WorkspaceOperationEvent`
- `WorkspaceOperation`
- `WorkspaceOperationRecorder`
- `op-journal`
- `op-replay`
- `op-restore`

Operation journal 可以记录：

```text
create_file
create_dir
write { path, offset, object, len }
truncate
delete_path
rename_path
chmod
fsync
```

可选 Linux FUSE passthrough adapter 可以把 write-level operation 送入同一个 store。这样未来可以实现更细粒度的 time-travel：`checkpoint + redo[0..seq]`。

### 6.9 Native Linux enforcement layer

Shadox 的内置 Linux path 使用：

- `no_new_privs`
- rlimits
- Landlock filesystem restrictions
- basic seccomp blocklist

这些能力帮助最小权限执行和 policy diagnostics，但项目边界非常明确：**它不是 hardened multi-tenant sandbox**。如果生产场景需要强隔离，请在 shadox 外部提供 trusted boundary。

## 7. 使用案例：和 Agent 框架结合

### 7.1 LangGraph：把 shadox run 放进 tool node

LangGraph 适合表达 workflow state 和 durable execution；shadox 适合表达命令事务。

一个集成方式：

```python
import json
import subprocess
from pathlib import Path

def shadox_run(command: list[str], workspace: str = ".") -> dict:
    summary = Path(workspace) / ".shadox" / "last-summary.json"
    trace = Path(workspace) / ".shadox" / "last-trace.jsonl"
    summary.parent.mkdir(exist_ok=True)

    subprocess.run([
        "shadox", "run",
        "--profile", "workspace-write",
        "--allow-write", workspace,
        "--versioned-workspace", workspace,
        "--rollback-on-failure",
        "--summary", str(summary),
        "--trace", str(trace),
        "--",
        *command,
    ], check=False)

    return json.loads(summary.read_text())
```

LangGraph node 可以把返回的 summary 写入 graph state：

```python
def test_node(state):
    report = shadox_run(["cargo", "test"])
    return {
        "last_run": report,
        "needs_repair": report["failure"]["kind"] != "success",
    }
```

如果失败且 `fs.rolled_back=true`，后续节点可以安全地根据 trace 和 summary 重新规划。

### 7.2 OpenAI Agents SDK：通过 MCP 或 function tool 暴露

OpenAI Agents SDK 已支持 MCP servers，stdio MCP server 是最简单的本地接入方式之一[^openai-agents-mcp]。Shadox 可以有一个很薄的 MCP wrapper：

```text
tool: shadox.run
input:
  command: ["cargo", "test"]
  workspace: "."
  rollback_on_failure: true
output:
  summary_json
```

但 MCP 层不应该重新定义语义。它只需要把 CLI contract 暴露给 agent。

### 7.3 AutoGen：实现 CodeExecutor wrapper

AutoGen 的 code executor 已经是一个自然切入点。我们可以把“执行代码块”的底层命令换成：

```bash
shadox run \
  --versioned-workspace . \
  --rollback-on-failure \
  --summary .shadox/autogen-summary.json \
  --trace .shadox/autogen-trace.jsonl \
  -- python generated_code.py
```

这样 executor 返回的不只是 stdout/stderr，还可以返回：

- failure kind；
- changed files；
- rollback status；
- replay/materialize 指令；
- trace path。

### 7.4 IDE Agent：把 risky shell 替换成 shadox shell

IDE agent 可以设定一条简单规则：

> 任何可能修改 workspace 的命令，都通过 shadox run 执行。

例如：

```bash
shadox run --versioned-workspace . --rollback-on-failure -- npm run format
shadox run --versioned-workspace . --rollback-on-failure -- cargo fix --allow-dirty
shadox run --versioned-workspace . --rollback-on-failure -- python scripts/update_snapshots.py
```

这样 agent 可以大胆尝试，但失败后 workspace 不会被半成品污染。

## 8. 达到的效果：当前仓库验证与一次 rollback smoke 数据

下面数据来自当前仓库的本地验证，目的是说明功能闭环，不代表跨硬件、跨仓库的性能 benchmark。

### 8.1 测试覆盖结果

当前测试集：

| 测试类别 | 数量 | 覆盖重点 |
| --- | ---: | --- |
| library/unit tests | 203 | checkpoint、diff、rollback、commit、run/operation journal（append-only、replay、restore）、verify、gc、repair、prune、transaction helper、FUSE adapter（fuse feature） |
| CLI / MCP integration tests | 43 | `run` / `explain` / `fs *` 全子命令、MCP stdio 端到端（checkpoint、rollback、replay）、`agent-guide`、`capabilities` |
| config / trace / platform tests | 15 | TOML config、profiles、trace/summary schema、Linux runtime、FUSE mount、unsupported platform |
| 总计 | 261 | 全部通过（`--features fuse` 下） |

验证命令（与 CI 一致）：

```bash
cargo fmt --all --check
cargo test --all-targets --locked
cargo test --all-targets --features fuse --locked
cargo clippy --all-targets --all-features --locked -- -D warnings
```

### 8.2 WSL2 rollback smoke

实验命令在临时 workspace 里做两件事：

1. 把 `file.txt` 从 `before` 改成 `after`；
2. 新增 `generated.txt`；
3. 最后 `exit 7`；
4. shadox 使用 `--rollback-on-failure`。

实验结果：

```json
{
  "cli_status": 0,
  "wall_ms": 171,
  "exit_code": 7,
  "failure_kind": "exit_non_zero",
  "duration_ms": 109,
  "rolled_back": true,
  "committed": false,
  "changed_files": 2,
  "live_file": "before",
  "generated_exists": false,
  "trace_lines": 10,
  "summary_has_fs": true
}
```

这说明：

- child command 确实失败：`exit_code=7`；
- shadox 捕获到了失败类型：`failure_kind=exit_non_zero`；
- 两个文件变更被识别：`changed_files=2`；
- live workspace 已恢复：`file.txt` 回到 `before`，`generated.txt` 不存在；
- agent 仍有 trace 和 summary 可读；
- shadox CLI 自身返回成功，因为它成功完成了“运行并报告事务”的职责；child 的失败状态在 summary 中表达。

这点对 agent 很重要：agent 不应该只看 wrapper process 的 exit code，而应该读 `summary.json`。

## 9. 为什么这对 Agent 生态重要

Agent 的能力边界正在从“能否调用工具”转向“能否可靠地操作系统”。当工具只是搜索、计算、读数据库时，tool result 就够了；当工具开始修改代码库和文件系统时，我们需要更强的执行语义。

Shadox 提供的不是另一个 planner，而是一个可组合的执行层：

- 对 LangGraph，它是 tool node 后面的 command transaction；
- 对 OpenAI Agents SDK，它可以是 MCP tool；
- 对 AutoGen，它可以是 code executor backend；
- 对 IDE agent，它是 safer shell；
- 对 CI bot，它是自动修改的审计和恢复层；
- 对企业环境，它可以运行在已有 trusted boundary 内。

最关键的是，它不要求生态迁移。只要你能运行一个命令，就能使用 shadox。

## 10. 路线图

Shadox 当前已经具备：

- command-boundary checkpoint/diff/rollback/commit；
- JSONL trace；
- JSON summary；
- diagnostic hints；
- agent self-discovery；
- operation-level redo foundation；
- optional FUSE passthrough adapter；
- Linux CI 和 feature check。

接下来值得推进的方向：

### 10.1 MCP server

保持 thin wrapper，不引入新语义：

```text
shadox.capabilities
shadox.agent_guide
shadox.explain
shadox.run
shadox.fs_status
shadox.fs_rollback
shadox.fs_materialize
shadox.fs_replay
```

### 10.2 Capabilities schema

为 `docs/agent-capabilities.json` 增加 JSON Schema，并在 CI 中校验，方便第三方 agent 长期依赖。

### 10.3 More benchmark data

在不同规模 workspace 上测试：

- checkpoint latency；
- rollback latency；
- object store size；
- replay latency；
- operation-level journal overhead。

### 10.4 FUSE / operation-level time travel

继续完善 write-level redo 记录，让长运行命令也能恢复到更细粒度事件边界。

## 结语

Agent 时代的执行环境需要一个新抽象：不是更大的 framework，也不是重新实现一个 sandbox，而是一个可被 agent 理解的 command transaction layer。

Shadox 的目标就是把这层做好：

- 让 agent 知道命令发生了什么；
- 让失败不污染 workspace；
- 让历史状态可以 materialize；
- 让恢复不依赖模型猜测；
- 让外部隔离和执行控制解耦；
- 让任何 agent framework 都能用普通 CLI 或 MCP 接入。

如果我们相信未来的 agent 会越来越多地操作真实工程系统，那么“可观测、可回退、可审计的命令执行”就会成为基础设施能力。Shadox 正是在这个生态位上生长出来的项目。

---

## 参考资料

[^langgraph-overview]: [LangGraph Overview](https://docs.langchain.com/oss/python/langgraph/overview)
[^autogen-code-executors]: [AutoGen Code Executors](https://microsoft.github.io/autogen/0.2/docs/tutorial/code-executors/)
[^autogen-cli-executor]: [AutoGen Command Line Code Executor](https://microsoft.github.io/autogen/0.2/docs/topics/code-execution/cli-code-executor/)
[^mcp-intro]: [Model Context Protocol Introduction](https://modelcontextprotocol.io/docs/getting-started/intro)
[^mcp-tools]: [MCP Tools Specification](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)
[^openai-agents-mcp]: [OpenAI Agents SDK: Model Context Protocol](https://openai.github.io/openai-agents-js/guides/mcp/)
