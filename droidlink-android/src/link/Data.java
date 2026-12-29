package link;

import android.content.ClipData;
import java.io.*;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import static link.Wire.*;

final class Data {
    private static String utf8(byte[] bytes) throws Exception {
        return StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString();
    }
    static void putText(String text) throws IOException {
        try(ClipboardSync.Port port=ClipboardService.open()){
            port.write(text);
        }catch(Exception failure){throw new IOException("clipboard write rejected");}
    }
    static ClipData currentClip() throws Exception {
        return new ClipboardService.BinderPort().current();
    }
    static long clipTimestamp() throws Exception {
        return new ClipboardService.BinderPort().stamp();
    }
    static String plainText(ClipData clip) throws IOException {
        String text=ClipboardService.text(clip);
        check(text!=null,"no clipboard text");
        return text;
    }
    static byte[] readText() throws IOException {
        try(ClipboardSync.Port port=ClipboardService.open()){
            return ClipboardSync.encode(port.read());
        }catch(Exception failure){throw new IOException("clipboard read rejected");}
    }
    static void run(Wire w,Frame f) throws Exception {
        f.expect(f.type,0,0);
        if(f.type==SET_CLIP){
            ByteArrayOutputStream buf=new ByteArrayOutputStream();
            w.receive(buf,CHUNK);
            putText(utf8(buf.toByteArray()));
            w.empty(ACK,0,0);
        } else if(f.type==GET_CLIP){
            byte[] bytes=readText();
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
