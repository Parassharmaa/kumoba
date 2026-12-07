use super::{Body, error_event, full, stream_response};
use crate::{
    model::{CreateRequest, ExecRequest, RunRequest},
    service::{ApiError, ApiResult, Service},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use hyper::Response;
use kumoba::{Command, Termination};
use serde_json::json;
use std::{pin::Pin, sync::Arc, task::Poll, time::Duration};
use tokio::{io::AsyncWrite, sync::mpsc};
use tokio_util::sync::PollSender;

const PATH_LOOKUP: &str = "/usr/bin/env";

pub(super) async fn shell(
    service: Arc<Service>,
    id: String,
    body: crate::model::ShellRequest,
    upgrade: hyper::upgrade::OnUpgrade,
) -> ApiResult<Response<Body>> {
    let login = body.argv.is_empty();
    let (program, args) = match body.argv.split_first() {
        None => ("/bin/sh".to_string(), Vec::new()),
        Some((program, args)) if program.starts_with('/') => (program.clone(), args.to_vec()),
        Some(_) => (PATH_LOOKUP.to_string(), body.argv.clone()),
    };
    let mut command = Command::new(program)
        .args(args)
        .timeout(Duration::from_secs(3600));
    for (name, value) in body.env {
        command = command.env(name, value);
    }
    if let Some(cwd) = body.cwd {
        command = command.cwd(kumoba::GuestPath::new(cwd)?);
    }
    if let Some(user) = body.user {
        command = command.user(user);
    }
    let entry = service.entry(&id).await?;
    if !service.supports_shell(&entry).await {
        return Err(ApiError::Status(
            422,
            "this sandbox's image has no shell support; boot it from an image of kumoba 0.3 or later"
                .into(),
        ));
    }
    let (operation, agent, command) = service.running_agent(&id, Some(command), false).await?;
    let (mut sender, mut receiver) = agent
        .shell(
            command.expect("prepared command"),
            body.rows,
            body.cols,
            login,
        )
        .await?;
    tokio::spawn(async move {
        let _operation = operation;
        let Ok(upgraded) = upgrade.await else {
            return;
        };
        let (mut client_reader, mut client_writer) =
            tokio::io::split(hyper_util::rt::TokioIo::new(upgraded));
        let from_client = async {
            while let Ok(Some(frame)) = crate::terminal::read_frame(&mut client_reader).await {
                let input = match frame {
                    crate::terminal::Frame::Data(data) => {
                        kumoba::ShellInput::Data(STANDARD.encode(data))
                    }
                    crate::terminal::Frame::Resize { rows, cols } => {
                        kumoba::ShellInput::Resize { rows, cols }
                    }
                    crate::terminal::Frame::Eof => kumoba::ShellInput::Eof,
                    crate::terminal::Frame::Exit(_) => break,
                };
                if sender.send(&input).await.is_err() {
                    break;
                }
            }
        };
        let to_client = async {
            loop {
                let frame = match receiver.next().await {
                    Ok(Some(kumoba::ShellOutput::Data(data))) => match STANDARD.decode(data) {
                        Ok(bytes) => crate::terminal::Frame::Data(bytes),
                        Err(_) => break,
                    },
                    Ok(Some(kumoba::ShellOutput::Exit { code, signal })) => {
                        let status = code.or(signal.map(|signal| 128 + signal)).unwrap_or(1);
                        let _ = crate::terminal::write_frame(
                            &mut client_writer,
                            &crate::terminal::Frame::Exit(status),
                        )
                        .await;
                        break;
                    }
                    Ok(None) | Err(_) => break,
                };
                if crate::terminal::write_frame(&mut client_writer, &frame)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        };
        tokio::select! {
            () = from_client => {}
            () = to_client => {}
        }
    });
    Response::builder()
        .status(101)
        .header(hyper::header::CONNECTION, "upgrade")
        .header(hyper::header::UPGRADE, crate::terminal::PROTOCOL)
        .body(full(Bytes::new()))
        .map_err(|error| ApiError::Status(500, error.to_string()))
}

pub(super) async fn run(service: Arc<Service>, body: RunRequest) -> ApiResult<Response<Body>> {
    let (create, exec_request) = body.split();
    launch(service, create, true, |service, summary| async move {
        exec(service, &summary.meta.id, exec_request, true).await
    })
    .await
}

pub(super) async fn launch<F, Fut>(
    service: Arc<Service>,
    create: CreateRequest,
    ephemeral: bool,
    then: F,
) -> ApiResult<Response<Body>>
where
    F: FnOnce(Arc<Service>, crate::model::Summary) -> Fut + Send + 'static,
    Fut: Future<Output = ApiResult<Response<Body>>> + Send,
{
    let (mut reply, response) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let reserved = tokio::select! {
            reserved = service.reserve(&create) => reserved,
            () = reply.closed() => return,
        };
        let reservation = match reserved {
            Ok(reservation) => reservation,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let creating = service.create(create, true);
        tokio::pin!(creating);
        let created = tokio::select! {
            created = &mut creating => created,
            () = reply.closed() => {
                drop(reservation);
                if let Ok(summary) = creating.await {
                    discard(&service, &summary.meta.id, ephemeral).await;
                }
                return;
            }
        };
        let id = match created {
            Ok(summary) => summary.meta.id,
            Err(error) => {
                let _ = reply.send(Err(error));
                return;
            }
        };
        let started = tokio::select! {
            started = async {
                let _running = if ephemeral {
                    Some(service.operation(&id).await?)
                } else {
                    None
                };
                let mut summary = service.start_reserved(&id, reservation).await?;
                summary.meta.ephemeral = ephemeral;
                then(service.clone(), summary).await
            } => Some(started),
            () = reply.closed() => None,
        };
        match started {
            Some(Ok(response)) => deliver(&service, reply, response, &id, ephemeral).await,
            Some(Err(mut error)) => {
                discard(&service, &id, ephemeral).await;
                if let ApiError::Sandbox(kumoba::Error::BootFailed(failure)) = &mut error {
                    failure.forget_removed_log();
                }
                let _ = reply.send(Err(error));
            }
            None => discard(&service, &id, ephemeral).await,
        }
    });
    response.await.unwrap_or_else(|_| {
        Err(ApiError::Status(
            500,
            "the sandbox stopped starting unexpectedly".into(),
        ))
    })
}

type Reply = tokio::sync::oneshot::Sender<ApiResult<Response<Body>>>;

pub(super) async fn deliver(
    service: &Service,
    reply: Reply,
    response: Response<Body>,
    id: &str,
    ephemeral: bool,
) {
    if ephemeral {
        let _ = reply.send(Ok(response));
        return;
    }
    if reply.send(Ok(response)).is_err() {
        discard(service, id, ephemeral).await;
    } else if let Err(error) = service.keep(id).await {
        crate::service::log("create_keep_failed", id, Some(error));
    }
}

pub(super) async fn discard(service: &Service, id: &str, ephemeral: bool) {
    if let Err(error) = service.delete(id).await {
        let event = if ephemeral {
            "run_delete_failed"
        } else {
            "create_delete_failed"
        };
        crate::service::log(event, id, Some(error));
    }
}

struct EventWriter {
    sender: PollSender<Bytes>,
    kind: &'static str,
}

impl AsyncWrite for EventWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.sender.poll_reserve(context) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
            Poll::Ready(Ok(())) => {
                let mut line =
                    json!({"type": self.kind, "data": STANDARD.encode(data)}).to_string();
                line.push('\n');
                match self.sender.send_item(Bytes::from(line)) {
                    Ok(()) => Poll::Ready(Ok(data.len())),
                    Err(_) => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
                }
            }
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

pub(super) async fn exec(
    service: Arc<Service>,
    id: &str,
    body: ExecRequest,
    ephemeral: bool,
) -> ApiResult<Response<Body>> {
    let Some((program, args)) = body.argv.split_first() else {
        return Err(ApiError::bad_request("argv must not be empty"));
    };
    let (program, args) = if program.starts_with('/') {
        (program.clone(), args.to_vec())
    } else {
        (PATH_LOOKUP.to_string(), body.argv.clone())
    };
    let mut command = Command::new(program)
        .args(args)
        .timeout(Duration::from_millis(body.timeout_ms))
        .output_limit(kumoba_protocol::MAX_OUTPUT_LIMIT);
    for (name, value) in body.env {
        command = command.env(name, value);
    }
    if let Some(cwd) = body.cwd {
        command = command.cwd(kumoba::GuestPath::new(cwd)?);
    }
    if let Some(user) = body.user {
        command = command.user(user);
    }
    let (operation, agent, command) = service.running_agent(id, Some(command), false).await?;
    let command = command.expect("prepared command");
    let (sender, receiver) = mpsc::channel::<Bytes>(32);
    let id = id.to_string();
    if ephemeral {
        let mut line = json!({"type": "sandbox", "id": id}).to_string();
        line.push('\n');
        let _ = sender.try_send(Bytes::from(line));
    }
    tokio::spawn(async move {
        let mut stdout = EventWriter {
            sender: PollSender::new(sender.clone()),
            kind: "stdout",
        };
        let mut stderr = EventWriter {
            sender: PollSender::new(sender.clone()),
            kind: "stderr",
        };
        let result = tokio::select! {
            result = agent.exec_streamed(command, &mut stdout, &mut stderr) => Some(result),
            () = sender.closed() => None,
        };
        drop(operation);
        let event = result.map(|result| match result {
            Ok(summary) => match summary.termination {
                Termination::Exited(code) => {
                    json!({"type": "exit", "exitCode": code, "timedOut": false})
                }
                Termination::Signaled(signal) => {
                    json!({"type": "exit", "exitCode": 128 + signal, "signal": signal, "timedOut": false})
                }
                Termination::TimedOut => {
                    json!({"type": "exit", "exitCode": null, "timedOut": true})
                }
            },
            Err(error) => error_event(&ApiError::Sandbox(error)),
        });
        if ephemeral && let Err(error) = service.delete(&id).await {
            crate::service::log("run_delete_failed", &id, Some(error));
        }
        if let Some(event) = event {
            let mut line = event.to_string();
            line.push('\n');
            let _ = sender.send(Bytes::from(line)).await;
        }
    });
    Ok(stream_response("application/x-ndjson", receiver))
}
