use super::{read_source, Operation, Query, Value, Workspace};
use crate::tools::helpers::{analysis,analysis_program};
use serde_json::json;
use std::{fs, io::Read, path::Path, process::Command, sync::atomic::AtomicBool};

fn module_source(workspace:&Workspace,scope:&str,module:&str,executable:bool,project:&str)->Result<String,&'static str>{
    if module.split('.').any(|word|word.is_empty() || !word.chars().all(|c|c=='_' || c.is_alphanumeric())) {return Err("invalid Python module name");}
    let name=module.replace('.',"/");
    let entry=if executable{"__main__.py"}else{"__init__.py"};
    let mut candidates=Vec::new();
    for prefix in if executable {vec![""]} else {vec!["","src"]} {
        for suffix in [format!("{name}.py"),format!("{name}/{entry}")] {
            let path=Path::new(project).join(prefix).join(suffix);
            let name=path.to_str().ok_or("invalid Python source path")?.replace('\\',"/");
            if read_source(workspace,scope,&name).is_ok() {candidates.push(name);}
        }
    }
    match candidates.as_slice(){[only]=>Ok(only.clone()),[]=>Err("Python module source unavailable under this inspection directory"),_=>Err("ambiguous Python module locations; inspect the selected interpreter context")}
}

pub(super) fn inspect(workspace:&Workspace,scope:&str,query:&Query,cancel:&AtomicBool)->Result<Value,&'static str>{
    let mut steps=Vec::new();
    let mut symbol=query.symbol.clone();
    let source=if query.operation==Operation::Outline {query.source.clone().ok_or("outline requires source")?} else {
        let program=query.argv.first().and_then(|arg|Path::new(arg).file_stem()).and_then(|p|p.to_str()).unwrap_or("");
        if program.starts_with("python") && query.argv.get(1).is_some_and(|a|a=="-m"){
            let module=query.argv.get(2).ok_or("Python -m requires a module")?;
            module_source(workspace,scope,module,true,"")?
        } else if let Some(path)=query.source.as_ref().or_else(||query.argv.get(1).filter(|p|program.starts_with("python") && p.ends_with(".py"))){
            path.clone()
        } else {
            let name=query.select.as_deref().or_else(||query.argv.first().map(String::as_str)).ok_or("select a Python source, -m invocation or console script")?;
            let config=query.config.as_deref().unwrap_or("pyproject.toml");
            let text=read_source(workspace,scope,config)?;
            let manifest:toml::Value=toml::from_str(&text).map_err(|_|"invalid pyproject.toml")?;
            let target=manifest.get("project").and_then(|v|v.get("scripts")).and_then(|v|v.get(name)).and_then(|v|v.as_str()).ok_or("no matching project.scripts entry")?;
            let (module,callable)=target.split_once(':').ok_or("console script does not name a callable")?;
            let project=Path::new(config).parent().and_then(Path::to_str).unwrap_or("");
            steps.push(json!({"path":config,"key":format!("project.scripts.{name}"),"target":target}));
            symbol=Some(callable.to_owned());
            module_source(workspace,scope,module,false,project)?
        }
    };
    let contents=read_source(workspace,scope,&source)?;
    let program=analysis_program(workspace.root(),"python3").or_else(||analysis_program(workspace.root(),"python")).ok_or("Python source navigation requires an operator Python interpreter")?;
    let temp=analysis::temporary_directory(workspace.root())?;
    let input=temp.path().join("navigation.json");
    fs::write(&input,json!({"path":source,"source":contents,"symbol":symbol,"outline":query.operation==Operation::Outline,"steps":steps}).to_string()).map_err(|_|"cannot stage Python source")?;
    let mut command=Command::new(program);
    command.current_dir(temp.path()).env_clear().args(["-I","-S","-B","-c",include_str!("python_outline.py")]).arg(input);
    if let Some(system)=std::env::var_os("SYSTEMROOT"){command.env("SYSTEMROOT",system);}
    let (status,result)=analysis::run(command,cancel,|out|{
        let mut data=Vec::new();
        out.take(64*1024+1).read_to_end(&mut data).map_err(|_|"cannot read Python navigation results")?;
        if data.len()>64*1024 {return Err("Python navigation output exceeds 64 KiB; narrow the file");}
        Ok(data)
    })?;
    if !status.success(){return Err("Python source navigation unavailable; check syntax and interpreter version");}
    serde_json::from_slice(&result).map_err(|_|"invalid Python navigation result")
}
