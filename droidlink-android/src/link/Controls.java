package link;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import static link.Wire.*;

/** Validate before invoking Android. A denied operation never returns a previous clip. */
final class Controls {
    interface Target {
        void key(int display,int code,int meta) throws Exception;
        void text(int display,String text,boolean paste) throws Exception;
        String copy(int display) throws Exception;
        void scroll(int display,int x,int y,int vertical,int horizontal) throws Exception;
        void cancel() throws Exception;
        void screenPower(int display,boolean on) throws Exception;
    }
    private final Target target;
    private final int display;
    private final boolean lab;
    private int next=1;
    Controls(Target target,int display){this(target,display,false);}
    Controls(Target target,int display,boolean lab){
        this.target=target;this.display=display;this.lab=lab;
    }
    private static void reject(Wire w,Frame f,int id) throws IOException {
        w.send(REJECTED,0,f.display,f.seq,0,ByteBuffer.allocate(4).putInt(id).array(),4);
    }
    static boolean neutral(int code,int meta){return code>=19 && code<=22 && meta==0;}
    static boolean wheel(int x,int y,int v,int h){
        return x>=0 && x<65536 && y>=0 && y<65536 && (v!=0 || h!=0)
                && v>=-32768 && v<=32768 && h>=-32768 && h<=32768;
    }
    void apply(Wire wire,Frame f) throws IOException {
        f.expect(f.type,display,next);
        check(f.us==0,"input timestamp must be zero");
        if(++next==0)next=1;
        ByteBuffer data=ByteBuffer.wrap(f.data);
        int code=0,meta=0,x=0,y=0,v=0,h=0;
        String text=null;
        switch(f.type){
            case KEY:
                code=data.getInt();meta=data.getInt();
                check(code>=1 && code<=337 && (meta & ~0x11003)==0,"invalid key");
                break;
            case SCROLL:
                x=data.getInt();y=data.getInt();v=data.getInt();h=data.getInt();
                check(wheel(x,y,v,h),"invalid wheel");
                break;
            case TEXT: case PASTE:
                text=StandardCharsets.UTF_8.newDecoder().decode(data).toString();
                check(!text.isEmpty() && text.indexOf(0)<0,"invalid text");
                break;
            case SCREEN_POWER:
                code=data.get();
                check(code==0 || code==1,"invalid screen power request");
                break;
            case COPY: case CANCEL_TOUCH:break;
            default:throw new IOException("unknown control");
        }
        // Never map a request on another display onto the physical panel.
        if(f.type==SCREEN_POWER && (lab || display!=0)){
            reject(wire,f,2);
            return;
        }
        // Lab windows only consume unmodified DPAD directions and wheel events.
        // Keep rejected requests synchronized without reaching Android services.
        if(lab && f.type!=SCROLL && f.type!=CANCEL_TOUCH &&
                !(f.type==KEY && neutral(code,meta))){
            reject(wire,f,f.type==KEY?2:1);
            return;
        }
        byte[] reply=null;
        try {
            switch(f.type){
                case KEY: target.key(display,code,meta);break;
                case SCROLL: target.scroll(display,x,y,v,h);break;
                case TEXT: case PASTE: target.text(display,text,f.type==PASTE);break;
                case COPY:
                    String s=target.copy(display);
                    check(s!=null && s.length()>0 && s.length()<=CHUNK && s.indexOf(0)<0,"no fresh text");
                    reply=s.getBytes(StandardCharsets.UTF_8);
                    check(reply.length<=CHUNK,"copy too large");
                    break;
                case CANCEL_TOUCH: target.cancel();break;
                case SCREEN_POWER: target.screenPower(display,code==1);break;
            }
        } catch(Exception failure) {
            // Do not include content or binder exception messages on the wire.
            reject(wire,f,f.type==COPY || f.type==PASTE || f.type==TEXT?1:2);
            return;
        }
        if(reply==null)wire.empty(ACK,display,f.seq);
        else wire.send(CLIP_TEXT,0,display,f.seq,0,reply,reply.length);
    }
}
