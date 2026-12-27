package link;
import java.io.*;
import java.nio.*;
import java.util.*;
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
    public static void main(String[] a) throws Exception{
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
