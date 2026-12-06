<?php

declare(strict_types=1);

/** A private sace-server process and HTTP SGP client for the PHP fixtures. */
final class SgpFixture
{
    public const REPO = 'laravel-fixture';
    private const SESSION = 'php-e2e';

    private $process;
    private string $origin;
    private string $token;
    private array $sessions = [];

    public function __construct(private string $bin, private string $data, string $adapter, string $repo)
    {
        $this->command([
            'repo', 'register', '--data-dir', $data, '--id', self::REPO, '--root', $repo,
            '--adapter', 'php=' . json_encode([PHP_BINARY, $adapter], JSON_THROW_ON_ERROR),
            '--no-pin', '--no-default-text', '--import',
        ]);
        $token = $this->command(['token', 'create', '--data-dir', $data, '--agent', 'php-e2e', '--role', 'admin', '--repo', self::REPO]);
        $this->token = json_decode($token, true, 512, JSON_THROW_ON_ERROR)['token'];
        $this->start();
    }

    public static function binary(?string $argument): string
    {
        $root = dirname(__DIR__, 4);
        $name = 'sace-server' . (PHP_OS_FAMILY === 'Windows' ? '.exe' : '');
        $candidates = array_filter([
            $argument, getenv('SACE_SERVER_BIN'), "$root/target/release/$name", "$root/target/debug/$name",
        ]);
        foreach (explode(PATH_SEPARATOR, (string) getenv('PATH')) as $directory) {
            if ($directory !== '') {
                $candidates[] = $directory . DIRECTORY_SEPARATOR . $name;
            }
        }
        foreach ($candidates as $candidate) {
            $resolved = realpath($candidate);
            if ($resolved !== false && is_file($resolved) && is_executable($resolved)) {
                return $resolved;
            }
        }
        throw new RuntimeException('sace-server binary not found (pass it as the first argument or set SACE_SERVER_BIN)');
    }

    private function command(array $args): string
    {
        $process = proc_open([$this->bin, ...$args], [1 => ['pipe', 'w'], 2 => STDERR], $pipes);
        T::true(is_resource($process), "cannot start sace-server {$args[0]}");
        $stdout = stream_get_contents($pipes[1]);
        fclose($pipes[1]);
        T::eq(0, proc_close($process), "sace-server {$args[0]} failed");
        return (string) $stdout;
    }

    public function start(): void
    {
        $this->process = proc_open([
            $this->bin, 'serve', '--data-dir', $this->data, '--bind', '127.0.0.1:0', '--insecure-http', '--workers', '1',
        ], [1 => STDERR, 2 => STDERR], $pipes);
        T::true(is_resource($this->process), 'cannot start sace-server');
        try {
            $record = $this->data . '/serve.json';
            for ($i = 0; $i < 200; $i++) {
                $status = proc_get_status($this->process);
                T::true($status['running'], 'fixture server exited at startup');
                $state = json_decode((string) @file_get_contents($record), true);
                if (($state['pid'] ?? null) === $status['pid'] && isset($state['bind'])) {
                    $this->origin = 'http://' . $state['bind'];
                    return;
                }
                usleep(50000);
            }
            throw new RuntimeException('fixture server did not start');
        } catch (Throwable $error) {
            $this->close();
            throw $error;
        }
    }

    public function request(string $path, ?array $body = null, string $session = self::SESSION): array
    {
        $options = [
            'method' => $body === null ? 'GET' : 'POST',
            'header' => ["Authorization: Bearer {$this->token}", "X-Sace-Session: {$session}", 'Content-Type: application/json'],
            'timeout' => 60,
            'ignore_errors' => true,
        ];
        if ($body !== null) {
            $options['content'] = json_encode($body, JSON_THROW_ON_ERROR);
        }
        $reply = file_get_contents($this->origin . $path, false, stream_context_create(['http' => $options]));
        T::true($reply !== false, "fixture server did not answer {$path}");
        return json_decode($reply, true, 512, JSON_THROW_ON_ERROR);
    }

    public function pipeline(string $op, array $args = [], string $session = self::SESSION): array
    {
        $tx = ['ref' => 'main', 'keep_tx_on_error' => true];
        if (isset($args['tx_id'])) {
            $id = $args['tx_id'];
            $tx['tx_id'] = $id;
            $session = $this->sessions[$id];
            unset($args['tx_id']);
        }
        $reply = $this->request('/v1/repos/' . self::REPO . '/sgp', [
            'tx' => $tx, 'steps' => [['op' => $op] + $args],
        ], $session);
        if (isset($id) && ($reply['result']['tx_alive'] ?? true) === false) {
            unset($this->sessions[$id]);
        }
        return $reply;
    }

    public function begin(string $session = self::SESSION): int
    {
        // An empty preview opens the transaction without staging any edits.
        $reply = $this->pipeline('preview', [], $session);
        T::true($reply['ok'] === true, T::show($reply));
        $id = $reply['result']['tx_id'];
        $this->sessions[$id] = $session;
        return $id;
    }

    public function ok(string $op, array $args = []): array
    {
        $reply = $this->pipeline($op, $args);
        T::true(($reply['ok'] ?? false) === true, "SGP {$op} failed: " . T::show($reply));
        return $reply['result']['steps'][0]['result'];
    }

    public function symbol(string $id, bool $includeMetadata = false): array
    {
        return $this->ok('read', ['target' => $id, 'include_metadata' => $includeMetadata])['symbols'][0]['symbol'];
    }

    public function close(): void
    {
        proc_terminate($this->process);
        proc_close($this->process);
    }
}
