use super::{normalize_relative_path, Arguments, PreparedCall, ToolCall, ToolSchema, Workspace, INVALID};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::atomic::AtomicBool;

mod hardware;
mod native;
mod python;
mod rust;

#[derive(Clone,Debug,PartialEq,Eq,Deserialize)]
#[serde(rename_all="lowercase")]
pub(super) enum Operation { Outline, Entry }

#[derive(Clone,Debug,PartialEq,Eq,Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    operation: Operation,
    language: String,
    source: Option<String>,
    config: Option<String>,
    select: Option<String>,
    symbol: Option<String>,
    entry: Option<usize>,
    #[serde(default)]
    argv: Vec<String>,
}

pub(super) fn schema() -> ToolSchema {
    ToolSchema{name:"inspect_source",description:"Outline declarations in source order or trace a selected invocation to its entry point. Reports one-based line ranges, configuration evidence and unresolved dispatch.".into(),
        parameters:json!({"type":"object","additionalProperties":false,"required":["operation","language"],"properties":{
            "operation":{"type":"string","enum":["outline","entry"]},"language":{"type":"string","enum":["python","rust","c","cpp","verilog","systemverilog"]},
            "path":{"type":"string","description":"Workspace-relative scope directory."},"source":{"type":"string","description":"File below scope; required for outline."},
            "config":{"type":"string","description":"Project manifest, compile database or HDL configuration."},
            "select":{"type":"string","description":"Configured script, executable or target name."},"symbol":{"type":"string","description":"Optional callable, entry symbol or instance."},
            "entry":{"type":"integer","minimum":0,"description":"Compilation database entry index."},
            "argv":{"type":"array","items":{"type":"string"},"description":"Selected launch, link or simulation invocation."}
        }})}
}

pub(super) fn prepare(call:&ToolCall)->Result<PreparedCall,&'static str> {
    let mut raw=call.arguments.clone();
    let path=match raw.remove("path") {
        None=>String::new(),
        Some(Value::String(p))=>normalize_relative_path(&p).ok_or(INVALID)?,
        _=>return Err(INVALID)
    };
    let mut query:Query=serde_json::from_value(Value::Object(raw)).map_err(|_|INVALID)?;
    for field in [&mut query.source,&mut query.config].into_iter().flatten() {
        *field=normalize_relative_path(field).filter(|p|!p.is_empty()).ok_or(INVALID)?;
    }
    if query.operation==Operation::Outline && query.source.is_none(){return Err("outline requires a source file below the selected directory");}
    Ok(PreparedCall{tool:"inspect_source",path,arguments:Arguments::SourceNavigation(Box::new(query))})
}

fn read_source(workspace:&Workspace,scope:&str,path:&str)->Result<String,&'static str>{
    let name=normalize_relative_path(path).filter(|p|!p.is_empty()).ok_or("invalid source path below the inspection directory")?;
    let operand=if scope.is_empty(){name}else{format!("{scope}/{name}")};
    let input=workspace.open_read(&operand)?;
    let mut text=String::new();
    const LIMIT:u64=4*1024*1024;
    if input.size>LIMIT{return Err("source navigation input exceeds 4 MiB");}
    input.file.take(LIMIT+1).read_to_string(&mut text).map_err(|_|"cannot read UTF-8 source")?;
    if text.len() as u64>LIMIT{return Err("source navigation input exceeds 4 MiB");}
    Ok(text)
}

pub(super) fn run(workspace:&Workspace,scope:&str,query:&Query,cancel:&AtomicBool)->Result<String,&'static str>{
    let result=match query.language.as_str(){
        "python"=>python::inspect(workspace,scope,query,cancel)?,
        "rust"=>rust::inspect(workspace,scope,query)?,
        "c"|"cpp"=>native::inspect(workspace,scope,query,cancel)?,
        "verilog"|"systemverilog"=>hardware::inspect(workspace,scope,query,cancel)?,
        _=>return Err("source navigation is unavailable for this language")
    };
    let text=result.to_string();
    if text.len()>64*1024{return Err("source navigation result exceeds 64 KiB; narrow the file or selected target");}
    Ok(text)
}
