package link;
import java.io.*;
import java.nio.*;
import java.util.*;
import android.hardware.display.DisplayManagerGlobal;
public class ScreenProbe {
    static void check(boolean ok,String why){if(!ok)throw new AssertionError(why);}
    static void otherDisplayIsolated() throws Exception {
        ByteArrayOutputStream buf=new ByteArrayOutputStream();
        Wire wire=new Wire(null,buf);
        Screens screens=new Screens(17,720,1280);
        Screens.Mode a=new Screens.Mode(1080,2400,0), b=new Screens.Mode(1080,2400,1);
        check(screens.update(wire,Map.of(17,a)),"no initial change");
        check(!screens.update(wire,Map.of(17,a,21,a)),"other display triggered restart on add");
        check(!screens.update(wire,Map.of(17,a,21,b)),"other display triggered restart on rotate");
        check(!screens.update(wire,Map.of(17,a)),"other display triggered restart on remove");
        check(screens.source()==a,"target changed");
    }
    static void rotationWireEvent() throws Exception {
        ByteArrayOutputStream buf=new ByteArrayOutputStream();
        Wire wire=new Wire(null,buf);
        Screens screens=new Screens(17,720,1280);
        Screens.Mode a=new Screens.Mode(1080,2400,0), b=new Screens.Mode(1080,2400,2);
        check(screens.update(wire,Map.of(17,a)),"no initial change");
        check(screens.update(wire,Map.of(17,b)),"no rotation change");
        ByteBuffer packet=ByteBuffer.wrap(buf.toByteArray());
        check(packet.remaining()==104,"bad packet length");
        check(packet.get(57)==16&&packet.getInt(60)==17&&packet.getInt(64)==1,"event identity");
        check(packet.getInt(80)==4,"event code="+packet.getInt(80)+" expected 4");
        check(packet.getInt(84)==1080&&packet.getInt(88)==2400&&packet.getInt(92)==2,"event geometry");
        check(packet.getInt(96)==576&&packet.getInt(100)==1280,"event scale");
    }
    public static final class Simple {
        public int[] getDisplayIds(){return new int[]{0,17};}
    }
    public static final class WithFilter {
        public int[] getDisplayIds(boolean all){return all?new int[]{0,17,21}:new int[]{0,17};}
    }
    static void inputSource() {
        Screens.Mode lab=new Screens.Mode(540,960,0,"one",Screens.LAB_PREFIX+"a");
        check(lab.lab(),"lab unrecognized");
        check(lab.sameSource(new Screens.Mode(960,540,1,"one",lab.name)),"rotation changed target");
        check(!lab.sameSource(null),"lost source accepted");
        check(!lab.sameSource(new Screens.Mode(540,960,0,"two",lab.name)),"reused ID accepted");
        check(!lab.sameSource(new Screens.Mode(540,960,0,"one","other")),"lab escaped");
        check(!new Screens.Mode(540,960,0,null,"other").sameSource(
                new Screens.Mode(540,960,0,null,lab.name)),"renamed source accepted");
    }
    private static void deny(Screens.Reader reader,int id,String name) throws Exception {
        try {
            reader.requireCodecLab(id,name);
            throw new AssertionError("unexpected lab approval");
        } catch(IOException expected){}
    }

    private static void reflectedDisplay() throws Exception {
        Screens.Reader reader=new Screens.Reader();
        DisplayManagerGlobal service=DisplayManagerGlobal.getInstance();
        DisplayManagerGlobal.Info info=service.info;
        String expected=info.name;
        check(reader.snapshot().keySet().equals(Set.of(33)),"mirror or missing display leaked");
        check(reader.source(33).codecBars(),"valid lab name rejected");
        reader.requireCodecLab(33,expected);
        check(reader.findCodecLab(expected)==33,"private lab name lookup");
        try {reader.findCodecLab(Screens.codecName("dl-00000000000000000000000000000000"));
             throw new AssertionError("accepted unknown lab name");}
        catch(IOException rejected){}
        Screens.pinLab(reader.source(33),expected);
        for(Screens.Mode other:new Screens.Mode[]{null,new Screens.Mode(720,1280,0,"reused","other"),
                new Screens.Mode(720,1280,0,"reused",Screens.codecName("dl-00000000000000000000000000000000"))}){
            try {Screens.pinLab(other,expected);throw new AssertionError("recycled lab accepted");}
            catch(IOException rejected){}
        }
        deny(reader,0,expected);
        deny(reader,34,expected);
        deny(reader,104,expected);
        deny(reader,33,expected.substring(0,expected.length()-1));
        info.ownerUid=1000;deny(reader,33,expected);
        info.ownerUid=2000;
        info.flags=0;deny(reader,33,expected);
        info.flags=4;
        info.name="DroidPaneLab-dl-123-codec";
        check(!reader.source(33).codecBars(),"truncated name accepted");
        info.name=expected;
        info.rotation=1;info.logicalWidth=960;info.logicalHeight=540;
        Screens.Mode rotated=reader.source(33);
        check(rotated.rotation==1 && rotated.width==960 && rotated.height==540,"stale display info");
        service.info=null;
        check(reader.source(33)==null,"lost display still readable");
    }

    public static final class PanelBackend {
        int requests,last=-1;
        boolean granted;
        public boolean requestDisplayPower(int id,int state){
            check(id==0 && (state==0 || state==1),"invalid power target/state");
            requests++;
            last=state;
            return granted;
        }
    }
    private static void panel() throws Exception {
        PanelBackend backend=new PanelBackend();
        try(Screens.Panel panel=new Screens.Panel(backend)){
            panel.set(true);
            check(backend.requests==0,"unowned override reset");
            try {panel.set(false);throw new AssertionError("accepted denied power request");}
            catch(IOException denied){}
            panel.close();
            check(backend.requests==1,"reset despite previous denial");
            backend.granted=true;
            panel.set(false);
            panel.set(false);
            check(backend.requests==2 && backend.last==1,"power off");
            panel.set(true);
            check(backend.requests==3 && backend.last==0,"power policy reset");
            panel.set(false);
        }
        check(backend.requests==5 && backend.last==0,"override stranded on disconnect");
    }
    public static void main(String[] a) throws Exception{
        panel();
        System.out.println("display power override, rejection and disconnect restoration PASS");
        reflectedDisplay();
        System.out.println("reflected display ownership, privacy, exact name, fresh metadata and mirror filtering PASS");
        inputSource();
        System.out.println("display input identity, removal, reuse and lab isolation PASS");
        check(Arrays.equals(Screens.activeIds(new Simple()),new int[]{0,17}),"simple enumeration");
        check(Arrays.equals(Screens.activeIds(new WithFilter()),new int[]{0,17}),"filtered enumeration");
        System.out.println("display enumeration overloads PASS");
        ByteArrayOutputStream events=new ByteArrayOutputStream();
        Wire output=new Wire(null,events);
        Screens sources=new Screens(17,720,1280);
        check(sources.update(output,Map.of(17,new Screens.Mode(720,1280,0,"a"))),"first screen");
        check(sources.update(output,Map.of(17,new Screens.Mode(720,1280,0,"b"))),"screen replacement");
        ByteBuffer packet=ByteBuffer.wrap(events.toByteArray());
        check(packet.remaining()==156 && packet.getInt(80)==2 && packet.getInt(132)==1,
                "reused display id must publish removed then added");
        System.out.println("reused display id PASS");
        otherDisplayIsolated();System.out.println("otherDisplayIsolated PASS");
        rotationWireEvent();System.out.println("rotationWireEvent PASS");
    }
}
