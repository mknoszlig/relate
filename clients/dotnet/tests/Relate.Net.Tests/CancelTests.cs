namespace Relate.Net.Tests;

public class CancelTests
{
    private const string Runaway = "UNWIND range(1, 10000000000) AS i RETURN count(i) AS c";

    private static async Task<Exception?> RunCancelledAsync(RelateConnection connection, Action<RelateConnection> canceller)
    {
        using var done = new CancellationTokenSource();
        Task statement = Task.Run(() => connection.Query(Runaway));
        Task repeater = Task.Run(async () =>
        {
            while (!done.IsCancellationRequested)
            {
                canceller(connection);
                await Task.Delay(10);
            }
        });

        Exception? failure = null;
        try
        {
            await statement.WaitAsync(TimeSpan.FromSeconds(30));
        }
        catch (Exception e)
        {
            failure = e;
        }

        await done.CancelAsync();
        await repeater;
        return failure;
    }

    [Fact]
    public async Task Cancel_EndsARunningStatement_AndTheConnectionStaysUsable()
    {
        using var t = new TestDb();

        Exception? failure = await RunCancelledAsync(t.Connection, c => c.Cancel());

        var error = Assert.IsType<RelateException>(failure);
        Assert.Equal("Neo.ClientError.Transaction.TransactionTimedOut", error.Code);
        Assert.Contains("query cancelled", error.Message);
        Assert.Equal(1L, t.Connection.Query("RETURN 1 AS n").Scalar<long>());
    }

    [Fact]
    public void Cancel_BetweenStatements_IsDropped()
    {
        using var t = new TestDb();

        t.Connection.Cancel();

        Assert.Equal(2L, t.Connection.Query("RETURN 2 AS n").Scalar<long>());
    }

    [Fact]
    public async Task QueryAsync_CancellationToken_EndsARunningStatement()
    {
        using var t = new TestDb();

        // A token that ends before the native call starts is a plain cancellation with no engine
        // error (the statement never ran): correct, but not what this test is about. A slow runner
        // (cold thread pool, first native load) can burn a short delay before the call begins, so
        // an attempt that ended unstarted retries with a longer delay. Every attempt is bounded.
        OperationCanceledException? failure = null;
        for (var delay = TimeSpan.FromMilliseconds(100); delay <= TimeSpan.FromSeconds(7); delay *= 4)
        {
            using var cts = new CancellationTokenSource(delay);
            failure = await Assert.ThrowsAnyAsync<OperationCanceledException>(
                () => t.Connection.QueryAsync(Runaway, cancellationToken: cts.Token).WaitAsync(TimeSpan.FromSeconds(30)));
            if (failure.InnerException is not null)
            {
                break;
            }
        }

        var inner = Assert.IsType<RelateException>(failure!.InnerException);
        Assert.Equal("Neo.ClientError.Transaction.TransactionTimedOut", inner.Code);
        Assert.Equal(3L, t.Connection.Query("RETURN 3 AS n").Scalar<long>());
    }

    [Fact]
    public async Task QueryAsync_ACancelledQueuedCall_DoesNotCancelTheRunningStatement()
    {
        using var t = new TestDb();
        const long rows = 10_000_000;
        Task<QueryResult> first = Task.Run(() => t.Connection.Query($"UNWIND range(1, {rows}) AS x RETURN count(x) AS n"));

        await CancelACallQueuedBehindAsync(t.Connection, first);

        Assert.Equal(rows, (await first.WaitAsync(TimeSpan.FromSeconds(30))).Scalar<long>());
        Assert.Equal(1L, t.Connection.Query("RETURN 1 AS n").Scalar<long>());
    }

    /// <summary>
    /// Queues a short-lived call behind <paramref name="running"/> and returns once its own token
    /// has cancelled it. When the running statement holds the connection the call waits and the token
    /// ends it. Whether it already does is not observable: a statement's parameters are built before
    /// the connection gate is taken, so a parameter-getter gate parks a call outside the connection,
    /// not inside it. A call that ran unqueued (the statement had not started yet) simply completes,
    /// and the next attempt is queued. Attempts are short and bounded; a running statement that
    /// already finished fails the test instead of looping.
    /// </summary>
    private static async Task CancelACallQueuedBehindAsync(RelateConnection connection, Task running)
    {
        const int attempts = 40;
        for (var attempt = 0; attempt < attempts; attempt++)
        {
            Assert.False(running.IsCompleted, "the running statement finished before a queued call was cancelled behind it: widen it");
            using var cts = new CancellationTokenSource(TimeSpan.FromMilliseconds(30));
            try
            {
                await connection.QueryAsync("RETURN 1 AS one", cancellationToken: cts.Token).WaitAsync(TimeSpan.FromSeconds(30));
            }
            catch (OperationCanceledException)
            {
                return;
            }

            await Task.Delay(10);
        }

        Assert.Fail($"no call was cancelled behind the running statement in {attempts} attempts");
    }

    [Fact]
    public void Cancel_AfterDispose_IsANoOp()
    {
        using var t = new TestDb();
        t.Connection.Dispose();

        t.Connection.Cancel();
        t.Connection.Cancel();
    }
}
