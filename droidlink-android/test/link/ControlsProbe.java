package link;

import java.io.*;
import java.nio.ByteBuffer;
import static link.Wire.*;

final class ControlsProbe implements Controls.Target {
    private int attempts,keys,scrolls,copies,typed,pasted,cancels;

    public void key(int display,int code,int meta) throws Exception {
        attempts++;
        if(code==67)throw new IOException("denied");
        check(display==17 && (code==66 && meta==0x1001 || code==22 && meta==0),"key mismatch");keys++;
    }
    public String copy(int display) throws Exception {
        attempts++;
        if(copies++>0)throw new IOException("private diagnostic");
        check(display==17,"copy display");return "选区 🐧";
    }
    public void text(int display,String text,boolean paste) throws Exception {
        attempts++;
        check(display==17 && text.equals(paste?"粘贴\n中😀":"中文 😀"),"UTF-8");
        if(paste)pasted++;else typed++;
    }
    public void scroll(int display,int x,int y,int v,int h) throws Exception {
        attempts++;
        check(display==17 && x==144 && y==450 && v==-240 && h==60,"wheel mismatch");
        scrolls++;
    }
    public void cancel(){attempts++;cancels++;}
    public void screenPower(int display,boolean on) throws IOException {
        attempts++;
        check(display==0 && !on,"power request redirected");
    }

    static void panelIsolation() throws Exception {
        for(int id:new int[]{0,17})for(boolean lab:new boolean[]{true,false}){
            ByteArrayOutputStream bytes=new ByteArrayOutputStream();
            Wire wire=new Wire(null,bytes);
            ControlsProbe target=new ControlsProbe();
            Controls controls=new Controls(target,id,lab);
            controls.apply(wire,new Frame(SCREEN_POWER,id,1,0,new byte[]{0}));
            boolean allowed=!lab && id==0;
            check(bytes.toByteArray()[5]==(allowed?ACK:REJECTED) && target.attempts==(allowed?1:0),
                    "panel isolation");
        }
    }

    static void run(Wire w) throws Exception {
        w.read().expect(LIVE_TOUCH,17,0);
        w.empty(ACK,17,0);
        ControlsProbe target=new ControlsProbe();
        Controls controls=new Controls(target,17);
        for(int i=0;i<8;i++)controls.apply(w,w.read());
        check(target.attempts==8 && target.keys==1 && target.scrolls==1 && target.copies==2 &&
            target.typed==1 && target.pasted==1 && target.cancels==1,"dispatch counts");
        VideoOutput v=new VideoOutput(w,17,0,()->0,true);
        v.configuration(new Screens.Mode(3200,1440,1),1280,576);
    }

    private static void invalid(int type, int display, int seq, byte[] data) throws Exception {
        Wire wire=new Wire(null,new ByteArrayOutputStream());
        try {
            new Controls(new ControlsProbe(),17).apply(wire,new Frame(type,display,seq,0,data));
            throw new AssertionError("accepted invalid control");
        } catch(IOException expected){}
    }
    static void labIsolation() throws Exception {
        ByteArrayOutputStream output=new ByteArrayOutputStream();
        Wire wire=new Wire(null,output);
        ControlsProbe target=new ControlsProbe();
        Controls controls=new Controls(target,17,true);
        byte[] home=ByteBuffer.allocate(8).putInt(3).putInt(0).array();
        byte[] modified=ByteBuffer.allocate(8).putInt(22).putInt(0x1000).array();
        byte[] plain=ByteBuffer.allocate(8).putInt(22).putInt(0).array();
        byte[] wheel=ByteBuffer.allocate(16).putInt(144).putInt(450).putInt(-240).putInt(60).array();
        for(Frame frame:new Frame[]{
                new Frame(KEY,17,1,0,home),new Frame(KEY,17,2,0,modified),
                new Frame(COPY,17,3,0,new byte[0]),new Frame(PASTE,17,4,0,new byte[]{97}),
                new Frame(TEXT,17,5,0,new byte[]{98}),new Frame(KEY,17,6,0,plain),
                new Frame(SCROLL,17,7,0,wheel),new Frame(CANCEL_TOUCH,17,8,0,new byte[0])}){
            controls.apply(wire,frame);
        }
        ByteBuffer replies=ByteBuffer.wrap(output.toByteArray());
        for(int seq=1;seq<=8;seq++){
            int offset=replies.position();
            int len=seq<=5?4:0;
            check(replies.get(offset+5)==(seq<=5?REJECTED:ACK) && replies.getInt(offset+8)==17
                    && replies.getInt(offset+12)==seq && replies.getInt(offset+24)==len,"lab reply");
            if(len>0)check(replies.getInt(offset+28)==(seq<=2?2:1),"lab rejection reason");
            replies.position(offset+28+len);
        }
        check(!replies.hasRemaining() && target.attempts==3 && target.keys==1 && target.scrolls==1 && target.cancels==1
                && target.copies==0 && target.typed==0 && target.pasted==0,"lab isolation");
    }
    public static void main(String[] args) throws Exception {
        for(int code=1;code<=337;code++){
            check(Controls.neutral(code,0)==(code>=19 && code<=22),"unexpected lab key");
            check(!Controls.neutral(code,0x1000),"modified lab key");
        }
        labIsolation();
        panelIsolation();
        invalid(SCREEN_POWER,17,1,new byte[]{2});
        invalid(SCREEN_POWER,17,1,new byte[]{-1});
        System.out.println("JVM power command bounds and physical display isolation PASS");
        System.out.println("JVM isolated display controls, clipboard rejection and sequence recovery PASS");
        invalid(KEY,17,1,new byte[8]);
        invalid(KEY,17,1,ByteBuffer.allocate(8).putInt(66).putInt(4).array());
        invalid(TEXT,17,1,new byte[]{(byte)0xc3,0x28});
        invalid(PASTE,17,1,new byte[]{0});
        invalid(SCROLL,17,1,new byte[16]);
        invalid(SCROLL,17,1,ByteBuffer.allocate(16).putInt(65536).putInt(1).putInt(120).putInt(0).array());
        invalid(COPY,18,1,new byte[0]);
        invalid(CANCEL_TOUCH,17,0,new byte[0]);
        System.out.println("JVM controls bounds, UTF-8, display and sequence rejection PASS");
    }
}
