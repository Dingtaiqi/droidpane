package link;

import android.content.ClipData;
import android.content.ClipDescription;
import android.os.IBinder;
import java.io.*;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import static link.Wire.*;

final class Data {
    private static String utf8(byte[] bytes) throws Exception {
        return StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString();
    }
    private static Object clipboard(String name,ClipData value) throws Exception {
        Object binder=Class.forName("android.os.ServiceManager")
            .getMethod("getService",String.class).invoke(null,"clipboard");
        Object service=Class.forName("android.content.IClipboard$Stub")
            .getMethod("asInterface",IBinder.class).invoke(null,binder);
        int user=(Integer)Class.forName("android.app.ActivityManager").getMethod("getCurrentUser").invoke(null);
        for(Method m:Class.forName("android.content.IClipboard").getMethods()){
            if(!m.getName().equals(name))continue;
            Class<?>[] types=m.getParameterTypes();Object[] args=new Object[types.length];
            int strings=0,ints=0;
            for(int i=0;i<types.length;i++){
                if(types[i]==ClipData.class)args[i]=value;
                else if(types[i]==String.class)args[i]=strings++==0?"com.android.shell":null;
                else if(types[i]==int.class)args[i]=ints++==0?user:0;
                else throw new IOException("unsupported clipboard API");
            }
            return m.invoke(service,args);
        }
        throw new IOException("clipboard API not available");
    }
    static void putText(String text) throws Exception {
        clipboard("setPrimaryClip",ClipData.newPlainText("DroidPane",text));
        // A successful binder return is also possible when the system silently
        // declines the write. Never acknowledge success or paste stale data.
        check(text.equals(plainText(currentClip())),"clipboard unavailable");
    }
    static ClipData currentClip() throws Exception {
        return (ClipData)clipboard("getPrimaryClip",null);
    }
    static long clipTimestamp() throws Exception {
        ClipDescription description=(ClipDescription)clipboard("getPrimaryClipDescription",null);
        return description==null?-1:description.getTimestamp();
    }
    static String plainText(ClipData clip) throws IOException {
        check(clip!=null && clip.getItemCount()>0,"no clipboard text");
        CharSequence text=clip.getItemAt(0).getText();
        check(text!=null && text.length()<=CHUNK,"unavailable clipboard text");
        return text.toString();
    }
    static void run(Wire w,Frame f) throws Exception {
        f.expect(f.type,0,0);
        if(f.type==SET_CLIP){
            ByteArrayOutputStream buf=new ByteArrayOutputStream();
            w.receive(buf,CHUNK);
            putText(utf8(buf.toByteArray()));
            w.empty(ACK,0,0);
        } else if(f.type==GET_CLIP){
            byte[] bytes=plainText(currentClip()).getBytes(StandardCharsets.UTF_8);
            w.transmit(new ByteArrayInputStream(bytes),CHUNK);
        } else {
            File path=new File(utf8(f.data));
            check(path.isAbsolute() && path.getParentFile()!=null,"absolute file path required");
            if(f.type==PUSH){
                check(!path.exists(),"destination exists");
                File stage=File.createTempFile(".droidlink-",".part",path.getParentFile());
                try {
                    try(FileOutputStream dst=new FileOutputStream(stage)){w.receive(dst,Long.MAX_VALUE);}
                    Files.move(stage.toPath(),path.toPath());
                    w.empty(ACK,0,0);
                } finally {stage.delete();}
            } else {
                check(path.isFile(),"not a regular file");
                try(FileInputStream in=new FileInputStream(path)){w.transmit(in,Long.MAX_VALUE);}
            }
        }
    }
}
