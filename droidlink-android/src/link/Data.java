package link;

import android.content.ClipData;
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
    private static ClipData clipboard(ClipData value) throws Exception {
        Object binder=Class.forName("android.os.ServiceManager")
            .getMethod("getService",String.class).invoke(null,"clipboard");
        Object service=Class.forName("android.content.IClipboard$Stub")
            .getMethod("asInterface",IBinder.class).invoke(null,binder);
        int user=(Integer)Class.forName("android.app.ActivityManager").getMethod("getCurrentUser").invoke(null);
        String name=value==null?"getPrimaryClip":"setPrimaryClip";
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
            return (ClipData)m.invoke(service,args);
        }
        throw new IOException("clipboard API not available");
    }
    static void putText(String text) throws Exception {
        clipboard(ClipData.newPlainText("DroidPane",text));
    }
    static ClipData currentClip() throws Exception {
        return clipboard(null);
    }
    static void run(Wire w,Frame f) throws Exception {
        f.expect(f.type,0,0);
        if(f.type==SET_CLIP){
            ByteArrayOutputStream buf=new ByteArrayOutputStream();
            w.receive(buf,CHUNK);
            putText(utf8(buf.toByteArray()));
            w.empty(ACK,0,0);
        } else if(f.type==GET_CLIP){
            ClipData c=clipboard(null);
            check(c!=null && c.getItemCount()>0 && c.getItemAt(0).getText()!=null,"no clipboard text");
            byte[] bytes=c.getItemAt(0).getText().toString().getBytes(StandardCharsets.UTF_8);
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
