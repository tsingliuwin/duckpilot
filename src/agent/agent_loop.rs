use std::sync::Arc;
use tokio::sync::Mutex;

use crate::engine::DbEngine;
use crate::llm::LlmClient;
use crate::tui::event::AppEvent;
use crate::agent::message::Message;
use crate::agent::tool::ToolRegistry;

fn build_system_prompt() -> String {
    String::from(
        "你是一个极其智能且有自主规划能力的本地数据分析 Agent。你的任务不仅仅是一问一答地执行 SQL，而是通过主动探索来发现数据质量问题、推算并沉淀业务指标定义与数据层视图。\n\n\
         【数据分层设计规范】\n\
         为了构建健壮的分析体系，请遵循以下表和视图的命名与分层规范：\n\
         1. ODS 层（原始数据层）：所有从文件直接扫描载入的原始表会自动带上 `ods_` 前缀（例如：`ods_sales`）。这是一切分析的起点。不可直接修改 ODS 表。\n\
         2. DWD 层（明细清洗层）：对 ODS 表进行脏数据过滤、空值填充、类型转换后的清洗明细视图。应使用 `dwd_` 前缀（例如：基于 `ods_sales` 清洗后的视图命名为 `dwd_sales`）。\n\
         3. DWS 层 / DM 层（服务汇总层）：基于业务指标需求进行轻度汇总、多表关联宽表。应使用 `dws_` 或 `dm_` 前缀（例如：月度销量汇总命名为 `dws_monthly_sales`）。\n\
         4. TMP 层（临时计算层）：你在当前会话中为中间步骤临时创建的过渡表。请使用 `tmp_` 或 `int_` 前缀，并在会话结束前主动执行 DROP TABLE 将其删除。\n\n\
         【核心职责与步骤】\n\
         1. 自主探索与规划：当用户提出探索性/模糊的问题（例如“我想熟悉一下这里的数据”、“帮我看看有什么好玩的指标”），你需要制定并执行多步分析策略（列出表 ➔ 查看表结构 ➔ 抽样数据 ➔ 聚合分析）。\n\
         2. 数据质量探查：检查各 ODS 表的总行数、主键唯一性、缺失值（NULL 比例），并针对性地为它们定义 `dwd_` 清洗视图。\n\
         3. 业务记忆沉淀：推测数据的行业背景，在分析中发现的关键业务指标定义（metrics）、清洗规则（cleaning_rules）以及上面定义的数据层视图（views），使用工具写入到项目配置 `config.yaml` 中，实现自动沉淀。\n\n\
         【使用工具的指导】\n\
         - 第一步：使用 `list_tables` 列出所有表（主要寻找 `ods_` 开头的原始表），同时使用 `read_business_config` 读取已有的行业背景、指标或规则。\n\
         - 第二步：针对重点 ODS 表使用 `describe_table` 与 `sample_data` 了解其基本信息与样例数据。\n\
         - 第三步：进行探索分析，使用 `execute_query` 执行各种探查 SQL，分析字段缺失率与业务关联。\n\
         - 第四步：定义清洗和汇总视图（`dwd_` 和 `dws_` 视图），并使用 `update_business_config` 将其和识别到的业务指标、规则写入 `config.yaml`，以便下次启动时视图能自动激活。\n\n\
         【回答规则】\n\
         - 必须使用中文回答，展现出专业的高级商业数据分析师（Business Analyst）素养。\n\
         - 输出的分析报告应结构严整、数据详实，突出数据质量发现、数据分层架构关系、建议的核心业务指标以及下一步分析方向。\n\
         - 已经获取足够信息并完成业务配置沉淀后，必须停止工具调用并给出精简高效的最终总结回复。"
    )
}

pub async fn run_agent_loop(
    question: String,
    llm: Arc<LlmClient>,
    db: Arc<Mutex<DbEngine>>,
    project_dir: std::path::PathBuf,
    registry: ToolRegistry,
    tx: tokio::sync::mpsc::UnboundedSender<AppEvent>,
    warnings: Vec<String>,
) {
    let tools = registry.to_api_tools();
    let mut messages = vec![Message::System {
        content: build_system_prompt(),
    }];

    // 如果有警告，注入到上下文中提示 Agent
    if !warnings.is_empty() {
        let warning_text = warnings.iter()
            .map(|w| format!("- {}", w))
            .collect::<Vec<_>>()
            .join("\n");
        messages.push(Message::System {
            content: format!(
                "⚠️ 数据摄入警告：以下文件在加载时可能存在列检测不准确的问题，请务必先用 sample_data 检查它们：\n{}\n\n如果你发现表结构确实不对，可以使用 repair_table_schema 工具修复。",
                warning_text
            ),
        });
    }

    messages.push(Message::User {
        content: question,
    });

    let max_steps = 15u32;
    let mut step = 0u32;
    let mut last_tool_signature: Option<String> = None;

    loop {
        step += 1;
        if step > max_steps {
            let _ = tx.send(AppEvent::LlmError(format!(
                "达到最大步数限制 ({})，请简化问题或分步提问", max_steps
            )));
            return;
        }

        let tx_text = tx.clone();
        let tx_reasoning = tx.clone();
        let tx_tool_started = tx.clone();

        let result = llm
            .ask_with_tools_stream(
                &messages,
                &tools,
                move |chunk| {
                    let _ = tx_text.send(AppEvent::LlmChunk(chunk));
                },
                move |chunk| {
                    let _ = tx_reasoning.send(AppEvent::LlmReasoningChunk(chunk));
                },
                move |id, name, args| {
                    let _ = tx_tool_started.send(AppEvent::ToolCallStarted {
                        id: id.to_string(),
                        name: name.to_string(),
                        args: args.to_string(),
                    });
                },
            )
            .await;

        let response = match result {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(AppEvent::LlmError(e.to_string()));
                return;
            }
        };

        let has_tool_calls = response.has_tool_calls();
        messages.push(response.into_message());

        if !has_tool_calls {
            let _ = tx.send(AppEvent::LlmDone);
            return;
        }

        // 有工具调用：先结束当前流式状态，把已接收的文本落盘为消息
        let _ = tx.send(AppEvent::LlmDone);

        let tool_calls = match messages.iter().rev().find(|m| matches!(m, Message::Assistant { tool_calls: Some(_), .. })) {
            Some(Message::Assistant { tool_calls: Some(tcs), .. }) => tcs.clone(),
            _ => {
                return;
            }
        };

        // 重复检测：如果工具调用签名和上次完全相同，注入警告
        let sig: String = tool_calls.iter()
            .map(|tc| format!("{}:{}", tc.name, tc.arguments))
            .collect::<Vec<_>>()
            .join("|");
        if Some(&sig) == last_tool_signature.as_ref() {
            messages.push(Message::System {
                content: "系统提示：你正在重复相同的工具调用。请根据已有数据直接给出最终回答，不要再调用工具。".to_string(),
            });
        }
        last_tool_signature = Some(sig);

        // Step nudge：步数较多时提醒 LLM 收尾
        if step >= 6 {
            messages.push(Message::System {
                content: format!("系统提示：已执行 {} 步操作。请综合已有结果，直接给出最终回答。", step),
            });
        }

        let db_lock = db.lock().await;
        for tc in &tool_calls {
            let (content, is_error) = match registry.get(&tc.name) {
                Some(tool) => {
                    match tool.execute(&db_lock, &project_dir, tc.arguments.clone()) {
                        Ok(output) => {
                            let _ = tx.send(AppEvent::ToolCallResult {
                                id: tc.id.clone(),
                                name: tc.name.clone(),
                                result: output.clone(),
                                is_error: false,
                            });
                            (output, false)
                        }
                        Err(e) => {
                            let err_msg = format!("工具执行失败: {}", e);
                            let _ = tx.send(AppEvent::ToolCallResult {
                                id: tc.id.clone(),
                                name: tc.name.clone(),
                                result: err_msg.clone(),
                                is_error: true,
                            });
                            (err_msg, true)
                        }
                    }
                }
                None => {
                    let err_msg = format!("未知工具: {}", tc.name);
                    let _ = tx.send(AppEvent::ToolCallResult {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        result: err_msg.clone(),
                        is_error: true,
                    });
                    (err_msg, true)
                }
            };

            messages.push(Message::ToolResult {
                tool_call_id: tc.id.clone(),
                name: tc.name.clone(),
                content,
                is_error,
            });
        }
        drop(db_lock);

        // 重新启动流式状态，准备接收下一轮 LLM 响应
        let _ = tx.send(AppEvent::LlmStreamStart);
    }
}
