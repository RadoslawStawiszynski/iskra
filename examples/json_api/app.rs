//! A small in-memory TODO service: the JSON API example, shared with the integration tests.

use iskra::middleware::{Compression, Cors, Logger};
use iskra::{Request, Response, Router, Status};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize)]
pub struct Todo {
    pub id: u32,
    pub title: String,
    pub done: bool,
}

#[derive(Deserialize)]
struct NewTodo {
    title: String,
}

#[derive(Deserialize)]
struct Patch {
    title: Option<String>,
    done: Option<bool>,
}

#[derive(Default)]
struct Store {
    next_id: u32,
    todos: Vec<Todo>,
}

type Shared = Arc<Mutex<Store>>;

fn json_error(status: Status, msg: &str) -> Response {
    Response::json(&serde_json::json!({ "error": msg })).with_status(status)
}

fn parse_id(req: &Request) -> Option<u32> {
    req.param("id")?.parse().ok()
}

/// Builds the application router.
pub fn app() -> Router {
    let store: Shared = Arc::new(Mutex::new(Store {
        next_id: 1,
        ..Default::default()
    }));

    let s = store.clone();
    let list = move |req: Request| {
        let s = s.clone();
        async move {
            let only_done = req.query_param("done").map(|v| v == "true");
            let g = s.lock().unwrap();
            let items: Vec<&Todo> = g
                .todos
                .iter()
                .filter(|t| only_done.is_none_or(|d| t.done == d))
                .collect();
            Response::json(&items)
        }
    };

    let s = store.clone();
    let create = move |req: Request| {
        let s = s.clone();
        async move {
            let Ok(new) = req.json::<NewTodo>() else {
                return json_error(
                    Status::BAD_REQUEST,
                    "expected JSON like {\"title\": \"...\"}",
                );
            };
            if new.title.trim().is_empty() || new.title.len() > 200 {
                return json_error(Status(422), "title must be 1-200 characters");
            }
            let mut g = s.lock().unwrap();
            let todo = Todo {
                id: g.next_id,
                title: new.title,
                done: false,
            };
            g.next_id += 1;
            g.todos.push(todo.clone());
            Response::json(&todo)
                .with_status(Status::CREATED)
                .header("Location", format!("/api/todos/{}", todo.id))
        }
    };

    let s = store.clone();
    let get_one = move |req: Request| {
        let s = s.clone();
        async move {
            let Some(id) = parse_id(&req) else {
                return json_error(Status::BAD_REQUEST, "id must be a number");
            };
            match s.lock().unwrap().todos.iter().find(|t| t.id == id) {
                Some(t) => Response::json(t),
                None => json_error(Status::NOT_FOUND, "no such todo"),
            }
        }
    };

    let s = store.clone();
    let update = move |req: Request| {
        let s = s.clone();
        async move {
            let Some(id) = parse_id(&req) else {
                return json_error(Status::BAD_REQUEST, "id must be a number");
            };
            let Ok(p) = req.json::<Patch>() else {
                return json_error(Status::BAD_REQUEST, "invalid JSON body");
            };
            let mut g = s.lock().unwrap();
            match g.todos.iter_mut().find(|t| t.id == id) {
                Some(t) => {
                    if let Some(title) = p.title {
                        t.title = title;
                    }
                    if let Some(done) = p.done {
                        t.done = done;
                    }
                    Response::json(&*t)
                }
                None => json_error(Status::NOT_FOUND, "no such todo"),
            }
        }
    };

    let s = store;
    let delete = move |req: Request| {
        let s = s.clone();
        async move {
            let Some(id) = parse_id(&req) else {
                return json_error(Status::BAD_REQUEST, "id must be a number");
            };
            let mut g = s.lock().unwrap();
            let before = g.todos.len();
            g.todos.retain(|t| t.id != id);
            if g.todos.len() < before {
                Response::new(Status::NO_CONTENT)
            } else {
                json_error(Status::NOT_FOUND, "no such todo")
            }
        }
    };

    Router::new()
        .with(Logger)
        .with(Cors::permissive())
        .with(Compression::default())
        .get("/", |_| async {
            Response::html(
                "<!doctype html><meta charset=utf-8><title>Iskra TODO API</title>\
                 <h1>Iskra TODO API</h1><p>Try: <code>curl localhost:8080/api/todos</code></p>",
            )
        })
        .get("/api/health", |_| async {
            Response::json(&serde_json::json!({ "status": "ok" }))
        })
        .get("/api/todos", list)
        .post("/api/todos", create)
        .get("/api/todos/:id", get_one)
        .put("/api/todos/:id", update)
        .delete("/api/todos/:id", delete)
        .fallback(|_| async { json_error(Status::NOT_FOUND, "unknown endpoint") })
}
