// SPDX-License-Identifier: MIT OR Apache-2.0
package link;

import java.io.EOFException;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.CharBuffer;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.util.Arrays;
import static link.Wire.*;

/** One control socket, one revision space. No clipboard bytes in diagnostics. */
final class ClipboardSync {
    interface Port extends AutoCloseable {
        long stamp() throws Exception;
        String read() throws Exception;
        void write(String text) throws Exception;
        default void polled() throws Exception {}
        @Override default void close() throws Exception {}
    }

    private static final byte[] EMPTY=new byte[0];
    private final Port source;
    private long stamp,revision=1;
    private int seq=1;
    private byte[] last;
    private ClipboardSync(Port port) throws Exception {
        source=port;
        stamp=source.stamp();
    }

    static byte[] encode(String text) throws IOException {
        check(text!=null && !text.isEmpty() && text.indexOf(0)<0 && text.length()<=CHUNK,
                "invalid clipboard text");
        ByteBuffer buf=StandardCharsets.UTF_8.newEncoder().encode(CharBuffer.wrap(text));
        check(buf.remaining()<=CHUNK,"clipboard too large");
        byte[] b=new byte[buf.remaining()];
        buf.get(b);
        return b;
    }
    private static byte[] digest(byte[] data) throws Exception {
        return MessageDigest.getInstance("SHA-256").digest(data);
    }

    private byte[] snapshot(boolean force) throws Exception {
        long current=source.stamp();
        if(!force && current==stamp)return EMPTY;
        String text=source.read();
        // Discard a racing snapshot. The next poll must retry the new label.
        if(current!=source.stamp())return EMPTY;
        if(current!=stamp){
            stamp=current;
            revision=Math.addExact(revision,1);
        }
        if(text==null){
            last=null;
            return EMPTY;
        }
        byte[] bytes=encode(text),id=digest(bytes);
        if(!force && Arrays.equals(id,last))return EMPTY;
        last=id;
        return bytes;
    }

    private void write(byte[] bytes) throws Exception {
        String text=StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString();
        check(!text.isEmpty() && text.indexOf(0)<0 && bytes.length<=CHUNK,"invalid clipboard text");
        long base=source.stamp();
        // A pending local push must not destroy a newer change on the device.
        check(base==stamp,"device clipboard changed");
        byte[] id=digest(bytes);
        if(Arrays.equals(id,last))return;
        source.write(text);
        long after=source.stamp();
        check(text.equals(source.read()) && after==source.stamp(),"write was not accepted");
        stamp=after;
        last=id;
        revision=Math.addExact(revision,1);
    }
    private void run(Wire wire) throws Exception {
        wire.send(ACK,0,0,0,revision,EMPTY,0);
        while(true){
            Frame f=wire.read();
            if(f.type==END){
                f.expect(END,0,0);
                check(f.us==0,"invalid clipboard close");
                return;
            }
            f.expect(f.type,0,seq);
            check(f.us==revision,"wrong clipboard revision");
            byte[] out;
            switch(f.type){
                case CLIP_WRITE:write(f.data);out=EMPTY;break;
                case CLIP_READ:out=snapshot(true);break;
                case CLIP_POLL:out=snapshot(false);source.polled();break;
                default:throw new IOException("unexpected clipboard operation");
            }
            wire.send(out.length==0?ACK:CLIP_UPDATE,0,0,seq,revision,out,out.length);
            if(++seq==0)seq=1;
        }
    }

    static void serve(Wire wire,Port port) throws IOException {
        try(Port acquired=port){
            new ClipboardSync(acquired).run(wire);
        }catch(EOFException disconnected){
            return;
        }catch(Exception unavailable){
            throw new IOException("clipboard unavailable, changed or denied");
        }
        // A trial may only be reported successful after guarded restoration.
        wire.empty(ACK,0,0);
    }
}
