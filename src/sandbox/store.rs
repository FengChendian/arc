//! Replace the transport below the S3 client. No socket, proxy or DNS lookup
//! is needed, including for signed multipart requests and placeholder reads.
use http::{Method, Request, Response};
use opendal::{
    Buffer, HttpBody, HttpTransport, HttpTransporter, Operator, raw::percent_decode_path,
};
use quick_xml::escape::escape;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock, Mutex},
};
use uuid::Uuid;

#[derive(Default)]
struct Bucket {
    objects: BTreeMap<String, Vec<u8>>,
    uploads: BTreeMap<String, BTreeMap<usize, Vec<u8>>>,
}

type Shared = Arc<Mutex<Bucket>>;
static BUCKETS: LazyLock<Mutex<BTreeMap<String, Shared>>> = LazyLock::new(Default::default);

struct Mock {
    name: String,
    bucket: Shared,
}

pub(crate) fn mock_operator(op: Operator, name: &str) -> Operator {
    let bucket = BUCKETS
        .lock()
        .unwrap()
        .entry(name.into())
        .or_insert_with(|| {
            let mut bucket = Bucket::default();
            bucket
                .objects
                .insert("示例项目/README.txt".into(), b"Arc sandbox\n".to_vec());
            bucket.objects.insert("空文件夹/".into(), vec![]);
            Arc::new(Mutex::new(bucket))
        })
        .clone();
    let mock = Mock {
        name: name.into(),
        bucket,
    };
    let context = op.context().with_http_transport(HttpTransporter::new(mock));
    op.with_context(context)
}

fn tag(bytes: &[u8]) -> String {
    format!("\"{}\"", hex::encode(Sha256::digest(bytes)))
}

fn response(status: u16, data: impl Into<Vec<u8>>) -> Response<HttpBody> {
    let bytes = data.into();
    let len = bytes.len() as u64;
    Response::builder()
        .status(status)
        .header("Content-Length", len)
        .body(HttpBody::new(
            futures_lite::stream::once(Ok(Buffer::from(bytes))),
            Some(len),
        ))
        .unwrap()
}

fn tagged(mut res: Response<HttpBody>, data: &[u8]) -> Response<HttpBody> {
    res.headers_mut().insert("etag", tag(data).parse().unwrap());
    res
}

impl Mock {
    fn list(&self, bucket: &Bucket, prefix: &str, delimiter: &str) -> Response<HttpBody> {
        let mut dirs = BTreeSet::new();
        let mut count = 0;
        let mut items = String::new();
        for (key, value) in &bucket.objects {
            let Some(suffix) = key.strip_prefix(prefix) else {
                continue;
            };
            if delimiter == "/"
                && let Some((dir, _)) = suffix.split_once('/')
            {
                dirs.insert(format!("{prefix}{dir}/"));
                continue;
            }
            count += 1;
            items.push_str(&format!(
                "<Contents><Key>{}</Key><LastModified>2026-01-01T00:00:00Z</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",
                escape(key), tag(value), value.len()
            ));
        }
        for dir in dirs {
            count += 1;
            items.push_str(&format!(
                "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                escape(&dir)
            ));
        }
        response(
            200,
            format!(
                "<ListBucketResult><Name>{}</Name><Prefix>{}</Prefix><Delimiter>{}</Delimiter><KeyCount>{count}</KeyCount><IsTruncated>false</IsTruncated>{items}</ListBucketResult>",
                escape(&self.name),
                escape(prefix),
                escape(delimiter)
            ),
        )
    }

    fn handle(&self, req: Request<Buffer>) -> Response<HttpBody> {
        let uri = req.uri();
        let args: BTreeMap<_, _> =
            url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .into_owned()
                .collect();
        let arg = |name: &str| args.get(name).map_or("", String::as_str);
        let mut bucket = self.bucket.lock().unwrap();
        if args.contains_key("list-type") {
            return self.list(&bucket, arg("prefix"), arg("delimiter"));
        }
        let Some(raw) = uri.path().strip_prefix(&format!("/{}/", self.name)) else {
            return response(400, "Invalid sandbox bucket");
        };
        let key = percent_decode_path(raw);
        let method = req.method();
        if args.contains_key("uploads") {
            let id = Uuid::new_v4().to_string();
            bucket.uploads.insert(id.clone(), BTreeMap::new());
            return response(
                200,
                format!(
                    "<InitiateMultipartUploadResult><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
                ),
            );
        }
        let old = bucket.objects.get(&key);
        let headers = req.headers();
        if headers
            .get("if-match")
            .is_some_and(|v| old.is_none_or(|data| v != tag(data).as_str()))
            || (old.is_some() && headers.contains_key("if-none-match"))
        {
            return response(412, "<Error><Code>PreconditionFailed</Code></Error>");
        }
        if let Some(src) = headers.get("x-amz-copy-source") {
            let Some(src) = src
                .to_str()
                .ok()
                .and_then(|p| p.strip_prefix(&format!("/{}/", self.name)))
            else {
                return response(400, "");
            };
            let Some(data) = bucket.objects.get(&percent_decode_path(src)) else {
                return response(404, "");
            };
            if !headers
                .get("x-amz-copy-source-if-match")
                .is_some_and(|v| v == tag(data).as_str())
            {
                return response(412, "");
            }
            if let Some(id) = args.get("uploadId") {
                let Some((start, end)) = headers
                    .get("x-amz-copy-source-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.strip_prefix("bytes="))
                    .and_then(|s| s.split_once('-'))
                else {
                    return response(400, "");
                };
                let Some(part) = data
                    .get(start.parse().unwrap_or(usize::MAX)..=end.parse().unwrap_or(usize::MAX))
                else {
                    return response(416, "");
                };
                let part = part.to_vec();
                let res = response(
                    200,
                    format!(
                        "<CopyPartResult><ETag>{}</ETag></CopyPartResult>",
                        tag(&part)
                    ),
                );
                let Some(parts) = bucket.uploads.get_mut(id) else {
                    return response(404, "");
                };
                parts.insert(arg("partNumber").parse().unwrap(), part);
                return res;
            }
            let data = data.clone();
            let res = response(
                200,
                format!(
                    "<CopyObjectResult><ETag>{}</ETag></CopyObjectResult>",
                    tag(&data)
                ),
            );
            bucket.objects.insert(key, data);
            return res;
        }
        if let Some(id) = args.get("uploadId") {
            let Some(parts) = bucket.uploads.get_mut(id) else {
                return response(404, "");
            };
            if let Ok(n) = arg("partNumber").parse::<usize>() {
                let data = req.body().to_vec();
                let res = tagged(response(200, ""), &data);
                parts.insert(n, data);
                return res;
            }
            let parts = bucket.uploads.remove(id).unwrap();
            if method == Method::DELETE {
                return response(204, "");
            }
            let data: Vec<_> = parts.into_values().flatten().collect();
            let res = response(
                200,
                format!(
                    "<CompleteMultipartUploadResult><ETag>{}</ETag></CompleteMultipartUploadResult>",
                    tag(&data)
                ),
            );
            bucket.objects.insert(key, data);
            return res;
        }
        match *method {
            Method::PUT => {
                let bytes = req.body().to_vec();
                let res = tagged(response(200, ""), &bytes);
                bucket.objects.insert(key, bytes);
                res
            }
            Method::DELETE => {
                bucket.objects.remove(&key);
                response(204, "")
            }
            Method::HEAD | Method::GET => {
                let Some(data) = old else {
                    return response(404, "<Error><Code>NoSuchKey</Code></Error>");
                };
                if method == Method::HEAD {
                    let mut res = response(200, "");
                    res.headers_mut()
                        .insert("content-length", data.len().into());
                    return tagged(res, data);
                }
                if let Some(range) = headers.get("range").and_then(|v| v.to_str().ok()) {
                    let Some((start, end)) =
                        range.strip_prefix("bytes=").and_then(|r| r.split_once('-'))
                    else {
                        return response(416, "");
                    };
                    let start = start.parse().unwrap_or(usize::MAX);
                    let end = end
                        .parse()
                        .unwrap_or(usize::MAX)
                        .min(data.len().saturating_sub(1));
                    let Some(bytes) = data.get(start..=end) else {
                        return response(416, "");
                    };
                    let mut res = response(206, bytes);
                    let header = format!("bytes {start}-{end}/{}", data.len());
                    res.headers_mut()
                        .insert("content-range", header.parse().unwrap());
                    return tagged(res, data);
                }
                tagged(response(200, data.as_slice()), data)
            }
            _ => response(405, ""),
        }
    }
}

impl HttpTransport for Mock {
    async fn fetch(&self, req: Request<Buffer>) -> opendal::Result<Response<HttpBody>> {
        Ok(self.handle(req))
    }
}
