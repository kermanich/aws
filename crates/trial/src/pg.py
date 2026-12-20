import base64,hashlib,hmac,json,os,socket,ssl,struct
def xor(a,b): return bytes(x^y for x,y in zip(a,b))
def mac(k,m): return hmac.new(k,m,hashlib.sha256).digest()
def handler(e,_=None):
    s=socket.create_connection((os.environ["DB_HOST"],int(os.environ.get("DB_PORT","5432"))),10)
    s.sendall(struct.pack("!II",8,80877103))
    if s.recv(1)==b"S":
        c=ssl.create_default_context(); c.check_hostname=False; c.verify_mode=ssl.CERT_NONE
        s=c.wrap_socket(s)
    f=s.makefile("rb")
    def msg(t,b): s.sendall(t+struct.pack("!I",len(b)+4)+b)
    def get():
        t=f.read(1); b=f.read(struct.unpack("!I",f.read(4))[0]-4)
        if t==b"E": raise Exception(b.replace(b"\0",b" ").decode())
        return t,b
    u,p=e["user"],e["password"]
    msg(b"",struct.pack("!I",196608)+b"user\0"+u.encode()+b"\0database\0postgres\0\0")
    get()
    n=base64.b64encode(os.urandom(18)).decode(); first="n=,r="+n
    msg(b"p",b"SCRAM-SHA-256\0"+struct.pack("!I",len(first)+3)+b"n,,"+first.encode())
    r=get()[1][4:].decode(); d=dict(x.split("=",1) for x in r.split(","))
    key=hashlib.pbkdf2_hmac("sha256",p.encode(),base64.b64decode(d["s"]),int(d["i"]))
    ck=mac(key,b"Client Key"); last="c=biws,r="+d["r"]
    sig=mac(hashlib.sha256(ck).digest(),(first+","+r+","+last).encode())
    msg(b"p",(last+",p="+base64.b64encode(xor(ck,sig)).decode()).encode())
    while get()[0]!=b"Z": pass
    def ask(q):
        msg(b"Q",q.encode()+b"\0"); out=None
        while True:
            t,b=get()
            if t==b"D": out=b[6:].decode()
            if t==b"Z": return out
    if e["op"]=="write":
        v=e["value"]
        if not v.replace("-","").isalnum(): raise Exception("bad value")
        ask("create table if not exists trial(v text)"); ask("insert into trial values('"+v+"')")
        return {"ok":True}
    return {"value":ask("select v from trial")}
