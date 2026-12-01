//! Authentication page shown before the Launcher WebView loads a Profile.

/// Render the finite same-origin login and browser-admission ceremony.
///
/// `target` is supplied by the authenticated route after validating its relative
/// path and removing the consumed one-time code from the query.
pub(crate) fn bootstrap_document(target: &str, browser_requests_allowed: bool) -> String {
    let serialized = serde_json::to_string(&(target, browser_requests_allowed))
        .expect("serializing a string and boolean to JSON cannot fail");
    let mut bootstrap_literal = String::with_capacity(serialized.len());
    for character in serialized.chars() {
        match character {
            '<' => bootstrap_literal.push_str("\\u003c"),
            '\u{2028}' => bootstrap_literal.push_str("\\u2028"),
            '\u{2029}' => bootstrap_literal.push_str("\\u2029"),
            character => bootstrap_literal.push(character),
        }
    }

    DOCUMENT.replacen(BOOTSTRAP_LITERAL, &bootstrap_literal, 1)
}

const BOOTSTRAP_LITERAL: &str = "__TOBKIRI_BOOTSTRAP_LITERAL_61F80D1D__";

const DOCUMENT: &str = r#"<!doctype html>
<html lang="ja"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Tobkiri · ブラウザアクセス</title>
<style>
:root{color-scheme:dark;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif}
*{box-sizing:border-box}body{margin:0;min-height:100vh;display:grid;place-items:center;
background:radial-gradient(ellipse at top,#202328,#111215 65%);color:#f5f5f7;padding:24px}
main{width:min(420px,100%);padding:32px;border:1px solid #ffffff16;border-radius:28px;
background:#242529b8;box-shadow:0 24px 80px #0005;text-align:center}
.icon{width:54px;height:54px;margin:0 auto 20px;background:#ffffff0b;border-radius:17px;
display:grid;place-items:center}.icon svg{width:28px;height:28px}h1{font-size:21px;margin:0 0 12px}
p{font-size:14px;line-height:1.7;color:#b9bac3;margin:0 0 20px}
button{border:0;border-radius:14px;background:#f0f0f5;color:#14151a;font:inherit;
font-weight:600;padding:14px 20px;width:100%;cursor:pointer}button:disabled{opacity:.5;cursor:wait}
button:focus-visible{outline:3px solid #9dafff;outline-offset:4px}
#status{min-height:42px;margin:20px 0 0;font-size:13px}small{display:block;color:#737580;
font-size:11px;margin-top:16px;overflow-wrap:anywhere}[hidden]{display:none!important}
@media(prefers-reduced-motion:no-preference){main{animation:appear .25s ease-out}
@keyframes appear{from{opacity:0;transform:translateY(8px)}to{opacity:1;transform:none}}}
</style></head><body><main>
<div class="icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor"
stroke-width="1.6"><rect x="5" y="10" width="14" height="11" rx="3"/>
<path d="M8 10V7a4 4 0 0 1 8 0v3"/><path d="M12 14v3"/></svg></div>
<h1>Launcherの承認が必要です</h1>
<p>このブラウザからTobkiriを開くには、<br>Tobkiri Launcherでアクセスを許可してください。</p>
<button id="request" type="button" hidden>アクセスをリクエスト</button>
<p id="status" role="status" aria-live="polite">Tobkiri Launcher authentication required</p>
<small id="origin"></small>
</main><script>
document.addEventListener('DOMContentLoaded',()=>{
const [target,requestAllowed]=__TOBKIRI_BOOTSTRAP_LITERAL_61F80D1D__;
const button=document.getElementById('request');
const status=document.getElementById('status');
document.getElementById('origin').textContent=location.origin;
let generation=0;
const messages={rate_limited:'リクエストが続いています。少し待ってから再度お試しください。',
queue_full:'別の承認を待っています。Launcherで確認してください。',
launcher_unavailable:'Launcherに接続できません。起動してから再度お試しください。',
invalid_request:'リクエストの期限が切れました。もう一度リクエストしてください。',
not_approved:'Launcherの承認を確認できませんでした。'};
const post=async(action,body)=>{
const response=await fetch('/api/panel/browser-access/'+action,{method:'POST',
credentials:'same-origin',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
const envelope=await response.json();
if(!response.ok||!envelope.success)throw new Error(envelope.data?.code||'invalid_request');
return envelope.data;
};
const enter=(data)=>{
if(!data?.csrf_token||!data?.journal_scope)throw new Error('invalid_request');
sessionStorage.setItem('rumi-panel-csrf',data.csrf_token);
sessionStorage.setItem('tobkiri-panel-journal-scope-v1',data.journal_scope);
if(data.target){location.replace(data.target)}else{location.replace(target)}
};
const fail=(error)=>{
button.disabled=false;button.textContent='もう一度リクエスト';
status.textContent=messages[error.message]||'接続を確認できませんでした。再度お試しください。';
};
const poll=async(requestId,token)=>{
if(token!==generation)return;
try{
const data=await post('status',{request_id:requestId});
if(token!==generation)return;
if(data.status==='approved'){
status.textContent='承認されました。Tobkiriを開いています…';
enter(await post('claim',{request_id:requestId}));return;
}
if(data.status==='denied'){
button.disabled=false;button.textContent='もう一度リクエスト';
status.textContent='アクセスは許可されませんでした。';return;
}
status.textContent='Launcherで承認を待っています…';
setTimeout(()=>poll(requestId,token),1000);
}catch(error){if(token===generation)fail(error);}
};
button.addEventListener('click',async()=>{
const token=++generation;button.disabled=true;status.textContent='Launcherにリクエストしています…';
try{const data=await post('request',{target});await poll(data.request_id,token);}
catch(error){if(token===generation)fail(error);}
});
const params=new URL(location.href).searchParams;
const code=params.get('code');
const requestId=params.get('request_id');
if(code){
status.textContent='Tobkiriに接続しています…';
fetch('/api/panel/auth/exchange',{method:'POST',credentials:'same-origin',
headers:{'Content-Type':'application/json'},body:JSON.stringify(requestId?{code,request_id:requestId}:{code})})
.then(r=>{if(!r.ok)throw new Error('authentication failed');return r.json()})
.then(v=>enter(v.data))
.catch(()=>{status.textContent='Tobkiri Launcher authentication failed';button.hidden=!requestAllowed;});
}else if(requestAllowed){button.hidden=false;status.textContent='許可すると、このブラウザでTobkiri Harnessを開けます。';}
});
</script></body></html>"#;

#[cfg(test)]
mod tests {
    use super::bootstrap_document;

    #[test]
    fn preserves_same_origin_auth_and_browser_request_exchange() {
        let document = bootstrap_document("/p/example/chat?tab=history", true);

        assert!(document.contains("/api/panel/auth/exchange"));
        assert!(document.contains("/api/panel/browser-access/'+action"));
        assert!(document.contains("post('claim',{request_id:requestId})"));
        assert!(document.contains("sessionStorage.setItem('rumi-panel-csrf'"));
        assert!(document.contains("sessionStorage.setItem('tobkiri-panel-journal-scope-v1'"));
        assert!(document.contains("location.replace(target)"));
        assert!(
            document
                .contains("const [target,requestAllowed]=[\"/p/example/chat?tab=history\",true]")
        );
        assert!(!document.contains("one-time-code-value"));
    }

    #[test]
    fn escapes_script_sensitive_target_text_without_rescanning_substitution() {
        let target = concat!(
            "/p/example?next=</script>&marker=",
            "__TOBKIRI_BOOTSTRAP_LITERAL_61F80D1D__&line=\u{2028}\u{2029}"
        );
        let document = bootstrap_document(target, false);

        assert!(!document.contains("?next=</script>"));
        assert!(document.contains(r"\u003c/script>"));
        assert!(document.contains(r"\u2028\u2029"));
        assert!(document.contains("marker=__TOBKIRI_BOOTSTRAP_LITERAL_61F80D1D__"));
        assert!(document.contains(",false]"));
        assert!(document.contains("const [target,requestAllowed]="));
    }
}
