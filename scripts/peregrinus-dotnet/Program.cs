// The .NET program scripts/peregrinus-curl-vm-check.sh runs when DOTNET_WIN names its published
// folder. It downloads one file over HTTPS once for each judge and prints its SHA-256:
//   net.exe <url> <judge>...   a judge is a PEM file, the only root trusted, or "machine", or
//                              "winhttp": the machine's roots too, but Windows' own HTTP client
using System;
using System.Net.Http;
using System.Net.Security;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;

Console.WriteLine("dotnet " + Environment.Version);
foreach (var judge in args[1..]) {
    var name = System.IO.Path.GetFileNameWithoutExtension(judge);
    if (judge == "winhttp") {
        await Get(name, new WinHttpHandler());
        continue;
    }
    using var handler = new HttpClientHandler();
    if (judge != "machine") {
        var root = new X509Certificate2(judge);
        handler.ServerCertificateCustomValidationCallback = (_, cert, chain, errors) => {
            chain.ChainPolicy.TrustMode = X509ChainTrustMode.CustomRootTrust;
            chain.ChainPolicy.CustomTrustStore.Add(root);
            chain.ChainPolicy.RevocationMode = X509RevocationMode.NoCheck;
            return chain.Build(cert) && (errors & SslPolicyErrors.RemoteCertificateNameMismatch) == 0;
        };
    }
    await Get(name, handler);
}

async System.Threading.Tasks.Task Get(string name, HttpMessageHandler handler) {
    try {
        using var client = new HttpClient(handler);
        var body = await client.GetByteArrayAsync(args[0]);
        Console.WriteLine($"{name}: got {Convert.ToHexString(SHA256.HashData(body)).ToLowerInvariant()}");
    } catch (HttpRequestException e) {
        Console.WriteLine($"{name}: refused, {e.InnerException?.GetType().Name}: {e.InnerException?.Message}");
    }
}
