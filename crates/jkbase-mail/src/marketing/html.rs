//! The pages' fixed markup. Only jkbase's own text and a few values the server vouches for (the
//! verified sender domain, list names that passed `valid_list`, tokens) are ever put in, all
//! escaped; nothing a tenant wrote reaches a page (P0-MAIL-11).

/// HTML-escape for text and double-quoted attribute values.
pub(super) fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

const STYLE: &str = "body{font:16px/1.5 system-ui,sans-serif;max-width:34rem;margin:3rem auto;\
padding:0 1rem;color:#1a1a1a}h1{font-size:1.3rem}button{font:inherit;padding:.5rem 1rem;\
margin:.25rem 0;cursor:pointer}input[type=email]{font:inherit;padding:.4rem;width:100%;\
box-sizing:border-box}label{display:block;margin:.3rem 0}.small{color:#555;font-size:.9rem}\
footer{margin-top:3rem;color:#777;font-size:.8rem}";

/// A whole page around `body` (already escaped markup). `script` adds `/pow.js`.
pub(super) fn page(title: &str, body: &str, script: bool) -> String {
    let script = if script {
        r#"<script src="/pow.js" defer></script>"#
    } else {
        ""
    };
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<meta name=\"robots\" content=\"noindex\"><title>{t}</title><style>{STYLE}</style>{script}\
</head><body><h1>{t}</h1>{body}<footer>Mail preferences are kept by jkbase, which delivers \
this sender's mail.</footer></body></html>",
        t = esc(title)
    )
}

/// The Content-Security-Policy every page carries: nothing loads but `/pow.js`, forms post only
/// back here, and no page can be framed.
pub(super) const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; \
form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// The re-subscribe form's solver. It finds the counter [`super::pow`] wants with a plain SHA-256
/// (WebCrypto's per-call promise makes a million small hashes far slower), then submits.
pub(super) const POW_JS: &str = r#""use strict";
(function(){
var K=new Uint32Array([0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2]);
var W=new Uint32Array(64);
function sha(b){var n=b.length,l=((n+9+63)>>6)<<6,m=new Uint8Array(l);m.set(b);m[n]=0x80;
var bits=n*8;m[l-4]=bits>>>24;m[l-3]=bits>>>16;m[l-2]=bits>>>8;m[l-1]=bits;
var h0=0x6a09e667,h1=0xbb67ae85,h2=0x3c6ef372,h3=0xa54ff53a,h4=0x510e527f,h5=0x9b05688c,h6=0x1f83d9ab,h7=0x5be0cd19;
for(var o=0;o<l;o+=64){for(var i=0;i<16;i++)W[i]=(m[o+4*i]<<24)|(m[o+4*i+1]<<16)|(m[o+4*i+2]<<8)|m[o+4*i+3];
for(i=16;i<64;i++){var x=W[i-15],y=W[i-2];W[i]=(((x>>>7|x<<25)^(x>>>18|x<<14)^(x>>>3))+W[i-7]+((y>>>17|y<<15)^(y>>>19|y<<13)^(y>>>10))+W[i-16])|0;}
var a=h0,b2=h1,c=h2,d=h3,e=h4,f=h5,g=h6,h=h7;
for(i=0;i<64;i++){var t1=(h+((e>>>6|e<<26)^(e>>>11|e<<21)^(e>>>25|e<<7))+((e&f)^(~e&g))+K[i]+W[i])|0;
var t2=(((a>>>2|a<<30)^(a>>>13|a<<19)^(a>>>22|a<<10))+((a&b2)^(a&c)^(b2&c)))|0;h=g;g=f;f=e;e=(d+t1)|0;d=c;c=b2;b2=a;a=(t1+t2)|0;}
h0=(h0+a)|0;h1=(h1+b2)|0;h2=(h2+c)|0;h3=(h3+d)|0;h4=(h4+e)|0;h5=(h5+f)|0;h6=(h6+g)|0;h7=(h7+h)|0;}
return [h0>>>0,h1>>>0];}
function zeros(w){var n=0;for(var i=0;i<2;i++){if(w[i]===0){n+=32;continue;}return n+Math.clz32(w[i]);}return n;}
var f=document.getElementById("resub");if(!f)return;
var st=document.getElementById("status");
f.addEventListener("submit",function(ev){
if(f.dataset.done==="1")return;ev.preventDefault();
var ch=f.elements["challenge"].value,bits=parseInt(ch.split(".")[2],10);
var addr=f.elements["address"].value.replace(/^[ \t\r\n]+|[ \t\r\n]+$/g,"");
f.elements["address"].value=addr;
var pre=new TextEncoder().encode(ch+"\n"+addr+"\n"),c=0;
st.textContent="Checking your browser…";f.querySelector("button").disabled=true;
function step(){var end=c+50000;for(;c<end;c++){var s=String(c),b=new Uint8Array(pre.length+s.length);
b.set(pre);for(var i=0;i<s.length;i++)b[pre.length+i]=s.charCodeAt(i);
if(zeros(sha(b))>=bits){f.elements["counter"].value=s;f.dataset.done="1";f.submit();return;}}
setTimeout(step,0);}
step();});
})();
"#;
