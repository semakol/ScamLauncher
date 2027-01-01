import io.netty.bootstrap.Bootstrap;
import io.netty.channel.*;
import io.netty.channel.nio.NioEventLoopGroup;
import io.netty.channel.socket.nio.NioSocketChannel;
import io.netty.buffer.ByteBuf;
import io.netty.buffer.Unpooled;
import java.io.*;
import java.net.*;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.concurrent.*;

// Standalone test. Run from check.mjs with the actual Minecraft Netty libraries.
public class ProxySmoke {
    public static void main(String[] args) throws Exception {
        CountDownLatch ok = new CountDownLatch(1);
        NioEventLoopGroup loop = new NioEventLoopGroup(1);
        try {
            Bootstrap b = new Bootstrap().group(loop).channel(NioSocketChannel.class)
                .option(ChannelOption.CONNECT_TIMEOUT_MILLIS, 2000)
                .handler(new SimpleChannelInboundHandler<ByteBuf>() {
                    protected void channelRead0(ChannelHandlerContext ctx, ByteBuf data) {
                        if (data.readByte() == 43) ok.countDown();
                    }
                });
            Channel c = b.connect("127.0.0.1", 25565).sync().channel();
            c.writeAndFlush(Unpooled.wrappedBuffer(new byte[]{42})).sync();
            if (!ok.await(3, TimeUnit.SECONDS)) throw new AssertionError("No proxy response");
            c.close().sync();
        } finally {
            loop.shutdownGracefully(0, 1, TimeUnit.SECONDS).sync();
        }
    }
}
