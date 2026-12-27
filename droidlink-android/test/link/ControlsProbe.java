package link;

import java.io.*;
import java.nio.ByteBuffer;
import static link.Wire.*;

final class ControlsProbe implements Controls.Target {
    private int keys,scrolls,copies,typed,pasted,cancels;

    public void key(int display,int code,int meta) throws Exception {
        if(code==67)throw new IOException("denied");
        check(display==17 && code==66 && meta==0x1001,"key mismatch");keys++;
    }
    public String copy(int display) throws Exception {
        if(copies++>0)throw new IOException("private diagnostic");
        check(display==17,"copy display");return "选区 🐧";
    }
    public void text(int display,String text,boolean paste) throws Exception {
        check(display==17 && text.equals(paste?"粘贴\n中😀":"中文 😀"),"UTF-8");
        if(paste)pasted++;else typed++;
    }
    public void scroll(int display,int x,int y,int v,int h) throws Exception {
        check(display==17 && x==144 && y==450 && v==-240 && h==60,"wheel mismatch");
        scrolls++;
    }
    public void cancel(){cancels++;}

    static void run(Wire w) throws Exception {
        w.read().expect(LIVE_TOUCH,17,0);
        w.empty(ACK,17,0);
        ControlsProbe target=new ControlsProbe();
        Controls controls=new Controls(target,17);
        for(int i=0;i<8;i++)controls.apply(w,w.read());
        check(target.keys==1 && target.scrolls==1 && target.copies==2 &&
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
    public static void main(String[] args) throws Exception {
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
