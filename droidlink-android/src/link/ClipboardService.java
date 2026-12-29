// SPDX-License-Identifier: MIT OR Apache-2.0
package link;

import android.content.ClipData;
import android.content.ClipDescription;
import android.os.IBinder;
import android.os.PersistableBundle;
import java.io.IOException;
import java.lang.reflect.Method;
import java.util.Arrays;
import java.util.Objects;
import java.util.UUID;
import java.nio.ByteBuffer;
import static link.Wire.*;

/** Text-only Android clipboard. Explicit denials are never retried through another service. */
final class ClipboardService {
    // Diagnostic values are internal operation names, never labels or payloads.
    private static final ThreadLocal<String> step=ThreadLocal.withInitial(()->"initialization");
    static ClipboardSync.Port open() throws Exception {
        try {
            return new BinderPort();
        }catch(ClassNotFoundException | NoSuchMethodException unavailable){
            return CommandClipboard.open();
        }
    }
    static void serve(Wire wire,Frame frame) throws IOException {
        try {
            frame.expect(frame.type,0,0);
            check(frame.us==0,"bad clipboard handshake");
            boolean trial=frame.type==CLIP_TRIAL;
            ClipboardSync.Port port=trial?new Trial(frame.data):open();
            ClipboardSync.serve(wire,port);
        }catch(Exception failure){
            // Never leak Binder diagnostics, labels or text through the launch log.
            String location=step.get();
            Throwable cause=failure;
            while(cause.getCause()!=null)cause=cause.getCause();
            throw new IOException("text clipboard unavailable at "+location+
                    " ("+cause.getClass().getSimpleName()+")");
        }
    }

    static boolean plain(ClipData data){
        if(data==null || data.getItemCount()!=1)return false;
        ClipDescription description=data.getDescription();
        if(description==null || !description.hasMimeType(ClipDescription.MIMETYPE_TEXT_PLAIN))return false;
        PersistableBundle flags=description.getExtras();
        if(flags!=null && flags.getBoolean("android.content.extra.IS_SENSITIVE",false))return false;
        ClipData.Item item=data.getItemAt(0);
        return item.getText()!=null && item.getUri()==null && item.getIntent()==null;
    }
    static String text(ClipData data) throws IOException {
        if(!plain(data))return null;
        CharSequence chars=data.getItemAt(0).getText();
        if(chars.length()==0 || chars.length()>CHUNK)return null;
        String s=chars.toString();
        try {ClipboardSync.encode(s);}
        catch(IOException invalid){return null;}
        return s;
    }

    static final class BinderPort implements ClipboardSync.Port {
        final Object service;
        final Class<?> api;
        final int user;
        private long fallback;
        private String previous;

        BinderPort() throws Exception {
            step.set("binder lookup");
            Object binder=Class.forName("android.os.ServiceManager")
                .getMethod("getService",String.class).invoke(null,"clipboard");
            step.set("binder interface");
            api=Class.forName("android.content.IClipboard");
            service=Class.forName("android.content.IClipboard$Stub")
                .getMethod("asInterface",IBinder.class).invoke(null,binder);
            check(service!=null,"clipboard service unavailable");
            step.set("current user");
            user=currentUser();
            method("getPrimaryClip");
            method("setPrimaryClip");
            method("getPrimaryClipDescription");
        }

        private static int currentUser() throws Exception {
            return (Integer)Class.forName("android.app.ActivityManager").getMethod("getCurrentUser").invoke(null);
        }
        Method method(String name) throws NoSuchMethodException {
            step.set("signature "+name);
            for(Method m:api.getMethods()){
                if(!m.getName().equals(name))continue;
                int clips=0,strings=0,ints=0;
                for(Class<?> type:m.getParameterTypes()){
                    if(type==ClipData.class)clips++;
                    else if(type==String.class)strings++;
                    else if(type==int.class)ints++;
                    else {clips=-10;break;}
                }
                if(clips==("setPrimaryClip".equals(name)?1:0) &&
                        strings>=1 && strings<=2 && ints<=2)return m;
            }
            throw new NoSuchMethodException(name);
        }
        private Object call(String name,ClipData clip) throws Exception {
            check(currentUser()==user,"active user changed");
            Method m=method(name);
            Class<?>[] types=m.getParameterTypes();
            Object[] args=new Object[types.length];
            int strings=0,ints=0;
            for(int i=0;i<types.length;i++){
                if(types[i]==ClipData.class)args[i]=clip;
                else if(types[i]==String.class)args[i]=strings++==0?"com.android.shell":null;
                else if(types[i]==int.class)args[i]=ints++==0?user:0;
                else throw new IOException("unknown clipboard signature");
            }
            step.set("service "+name);
            return m.invoke(service,args);
        }
        ClipData current() throws Exception {return (ClipData)call("getPrimaryClip",null);}
        void set(ClipData clip) throws Exception {call("setPrimaryClip",clip);}
        boolean has() throws Exception {return Boolean.TRUE.equals(call("hasPrimaryClip",null));}
        void clear() throws Exception {call("clearPrimaryClip",null);}
        public long stamp() throws Exception {
            ClipDescription d=(ClipDescription)call("getPrimaryClipDescription",null);
            if(d==null){previous=null;return -1;}
            if(d.getTimestamp()>0)return d.getTimestamp();
            // Some builds expose a description but not a timestamp.
            String s=read();
            if(!Objects.equals(previous,s)){previous=s;fallback++;}
            return -2-fallback;
        }
        public String read() throws Exception {return text(current());}
        public void write(String s) throws Exception {
            ClipboardSync.encode(s);
            set(ClipData.newPlainText("DroidPane",s));
            check(s.equals(read()),"clipboard write not confirmed");
        }
    }

    /** A device test preserves the previous item on the device. A concurrent
     * user edit always wins over a test write or a restoration attempt. */
    private static final class Trial implements ClipboardSync.Port {
        private final BinderPort clipboard=new BinderPort();
        private final ClipData original;
        private final String first,second;
        private final long initial;
        private String owned;
        private long version=1;
        private final Thread cleanup;

        Trial(byte[] key) throws Exception {
            step.set("keyguard service");
            Object tokenService=Class.forName("android.os.ServiceManager")
                    .getMethod("getService",String.class).invoke(null,"window");
            Object wm=Class.forName("android.view.IWindowManager$Stub")
                    .getMethod("asInterface",IBinder.class).invoke(null,tokenService);
            Class<?> window=Class.forName("android.view.IWindowManager");
            boolean locked;
            try {
                step.set("keyguard query");
                locked=!Boolean.FALSE.equals(window.getMethod("isKeyguardLocked").invoke(wm));
            }catch(NoSuchMethodException newSignature){
                step.set("display keyguard query");
                locked=!Boolean.FALSE.equals(window.getMethod("isKeyguardLocked",int.class).invoke(wm,0));
            }
            step.set("keyguard locked");
            check(!locked,"unlock for clipboard test");
            step.set("clear interface");
            clipboard.method("clearPrimaryClip");
            step.set("snapshot");
            initial=clipboard.stamp();
            original=clipboard.current();
            if(original==null){
                step.set("initial ownership");
                check(!clipboard.has() && initial==-1,"cannot preserve clipboard");
            }else{
                step.set("existing protected or non-text clip");
                check(plain(original) && original.getItemAt(0).getHtmlText()==null
                    && text(original)!=null,"test requires one ordinary text item or an empty clipboard");
            }
            step.set("initial revision changed");
            check(clipboard.stamp()==initial,"clipboard changed");
            ByteBuffer bytes=ByteBuffer.wrap(key);
            String token=new UUID(bytes.getLong(),bytes.getLong()).toString().replace("-","");
            first="DroidPane "+token+" host\n 文字 😀 ";
            second="DroidPane "+token+" device\n 文字 😀 ";
            cleanup=new Thread(()->{
                try {restore();} catch(Exception ignored){}
            });
            Runtime.getRuntime().addShutdownHook(cleanup);
        }
        public long stamp(){return version;}
        public String read() throws Exception {
            check(owned!=null && owned.equals(clipboard.read()),"test ownership lost");
            return owned;
        }
        public synchronized void write(String s) throws Exception {
            check(owned==null && first.equals(s) && clipboard.stamp()==initial,"foreign clipboard write");
            step.set("first write");
            owned=first;
            clipboard.write(first);
            version++;
        }
        public synchronized void polled() throws Exception {
            if(first.equals(owned)){
                read();
                step.set("second write");
                owned=second;
                clipboard.write(second);
                version++;
            }
        }
        private synchronized void restore() throws Exception {
            if(owned==null)return;
            String now=clipboard.read();
            check(first.equals(now)||second.equals(now),"clipboard changed by another owner");
            if(original==null){
                step.set("restore empty");
                clipboard.clear();
                check(!clipboard.has(),"test clipboard did not clear");
            }else{
                step.set("restore previous item");
                clipboard.set(original);
                check(text(original).equals(clipboard.read()),"test clipboard did not restore");
            }
            owned=null;
        }
        public void close() throws Exception {
            restore();
            Runtime.getRuntime().removeShutdownHook(cleanup);
        }
    }
}
