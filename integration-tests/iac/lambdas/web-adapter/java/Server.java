import com.sun.net.httpserver.HttpServer;
import java.net.InetSocketAddress;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.util.concurrent.Executors;

public class Server {
    public static void main(String[] args) throws Exception {
        var server = HttpServer.create(new InetSocketAddress(8080), 0);
        server.setExecutor(Executors.newCachedThreadPool());
        var client = HttpClient.newHttpClient();
        var child = HttpRequest.newBuilder(URI.create("http://127.0.0.1:8080/child"))
                .timeout(Duration.ofSeconds(3)).build();
        server.createContext("/child", exchange -> {
            exchange.sendResponseHeaders(204, -1);
            exchange.close();
        });
        server.createContext("/", exchange -> {
            try (exchange) {
                client.send(child, HttpResponse.BodyHandlers.discarding());
                exchange.sendResponseHeaders(exchange.getRequestURI().getPath().equals("/error") ? 500 : 200, -1);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        });
        server.start();
    }
}
