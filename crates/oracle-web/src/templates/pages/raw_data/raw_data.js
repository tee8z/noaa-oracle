// Raw Data Page - DuckDB-based parquet file analyzer
// Only initializes when on the /raw page

// Only this page imports the pinned same-origin DuckDB/Arrow module.
// CDN +esm preload headers resolve against the wrong origin in WebKit.
let db = null;
let duckdb = null;
let rawDataBusy = false;
let datasetUsable = true;

// Pinned SHA-256 digests for `@duckdb/duckdb-wasm@1.29.0/dist/*` so compromised CDN responses
// are rejected before any Worker script or WebAssembly binary executes.
const DUCKDB_ASSET_SHA256 = {
  "duckdb-browser-mvp.worker.js":
    "f798d151c3db03d3f277f884acb882c7a324d5249ef540bdebb82d3cdafbbc37",
  "duckdb-mvp.wasm":
    "79c530032e746177e0406f3f1c4fa9f69fd7437e17a18587b1f8ab38dc5132ea",
  "duckdb-browser-eh.worker.js":
    "260b4773d2d78e5ab1106bc163ffd5b0b6eaeddedacf23190e9cafc9cc010d3d",
  "duckdb-eh.wasm":
    "00d45e5e074b7f7e17e45daabacb0fb67248eac8bd638a72cd1b42dad23788e4",
  "duckdb-browser-coi.worker.js":
    "aa373a59e7d8f7e28f3271ac068686ce24cc3ea81e653b0c2d49858ac236b837",
  "duckdb-browser-coi.pthread.worker.js":
    "ab8b55bbbfde2bdabdd1d26700f131fe97d5c7da79c65c43a3f7d3b0e28a9d2a",
  "duckdb-coi.wasm":
    "adf1253b78aa22be5df12e41b2d7770ed9a27c623d7d75d4ea4d68a55a53b847",
};

async function fetchVerifiedBlobUrl(url, mimeType) {
  const filename = new URL(url).pathname.split("/").pop();
  const expected = DUCKDB_ASSET_SHA256[filename];
  if (!expected) {
    throw new Error(`Unexpected DuckDB asset: ${filename}`);
  }
  const response = await fetch(url, { mode: "cors", credentials: "omit" });
  if (!response.ok) {
    throw new Error(`Failed to fetch ${filename}: HTTP ${response.status}`);
  }
  const bytes = await response.arrayBuffer();
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  const actual = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
  if (actual !== expected) {
    throw new Error(`Integrity check failed for ${filename}`);
  }
  return URL.createObjectURL(new Blob([bytes], { type: mimeType }));
}

async function initRawDataPage() {
  // Only run on the raw data page, once per visit.
  const page = document.getElementById("raw-data");
  if (!page || page.dataset.ready) {
    return;
  }
  page.dataset.ready = "true";

  try {
    duckdb = duckdb || (await import(page.dataset.duckdbModule));
  } catch (error) {
    console.error("DuckDB could not be loaded:", error);
    setStatus("DuckDB could not be loaded, so queries are unavailable.");
    return;
  }

  // Setup duckdb using SHA-256 verified worker and WebAssembly blobs.
  const JSDELIVR_BUNDLES = duckdb.getJsDelivrBundles();
  const bundle = await duckdb.selectBundle(JSDELIVR_BUNDLES);
  let worker_url = null;
  let wasm_url = null;
  let pthread_url = null;
  try {
    worker_url = await fetchVerifiedBlobUrl(bundle.mainWorker, "text/javascript");
    wasm_url = await fetchVerifiedBlobUrl(bundle.mainModule, "application/wasm");
    if (bundle.pthreadWorker) {
      pthread_url = await fetchVerifiedBlobUrl(bundle.pthreadWorker, "text/javascript");
    }
    const worker = new Worker(worker_url);
    const logger = new duckdb.ConsoleLogger();
    db = new duckdb.AsyncDuckDB(logger, worker);
    await db.instantiate(wasm_url, pthread_url);
  } catch (error) {
    console.error("DuckDB integrity or startup failed:", error);
    setStatus("DuckDB could not be verified, so queries are unavailable.");
    return;
  } finally {
    if (worker_url) URL.revokeObjectURL(worker_url);
    if (wasm_url) URL.revokeObjectURL(wasm_url);
    if (pthread_url) URL.revokeObjectURL(pthread_url);
  }

  // Wire up buttons
  const submitButton = document.getElementById("submit");
  if (submitButton) {
    submitButton.addEventListener("click", submitDownloadRequest);
  }

  const queryButton = document.getElementById("runQuery");
  if (queryButton) {
    queryButton.addEventListener("click", runQuery);
  }

  const clearButton = document.getElementById("clearQuery");
  if (clearButton) {
    clearButton.addEventListener("click", clearQuerys);
  }

  const downloadButton = document.getElementById("downloadCsv");
  if (downloadButton) {
    downloadButton.addEventListener("click", downloadCsv);
  }

  // Setup drag-to-scroll for query results
  setupDragScroll("queryResult-container");

  // Files are large (a day of forecasts is over 100 MB), so nothing
  // downloads until the reader asks.
  page.querySelectorAll("button[data-needs-db]").forEach((button) => {
    button.disabled = false;
  });
  setStatus("Ready. Choose a window and load the files.");
}

function setStatus(text) {
  const status = document.getElementById("raw-data-status");
  if (status) status.textContent = text;
}

function setRawDataBusy(busy) {
  rawDataBusy = busy;
  document.querySelectorAll("#raw-data [data-needs-db], #raw-data [data-query], #clearQuery, #start, #end, #observations, #forecasts").forEach((control) => {
    const query = control.id === "runQuery" || control.hasAttribute("data-query");
    control.disabled = busy || (query && !datasetUsable);
  });
  const download = document.getElementById("downloadCsv");
  if (download) download.disabled = busy || !lastResult;
}

// A new selection replaces the previous dataset, including when no files match.
// Clear results and schemas too, so no value from the old window looks current.
async function resetDataset() {
  clearQuerys();
  for (const table of ["forecasts", "observations"]) {
    const schema = document.getElementById(`${table}-schema`);
    if (schema) schema.value = "";
    updateSchemaStatus(table, "empty");
  }
  const conn = await db.connect();
  try {
    await conn.query("DROP TABLE IF EXISTS observations; DROP TABLE IF EXISTS forecasts;");
  } finally {
    await conn.close();
  }
}

async function submitDownloadRequest(event, autoRunQuery = false) {
  if (event) event.preventDefault();
  if (rawDataBusy) return;
  setRawDataBusy(true);
  let loaded = false;
  datasetUsable = false;
  try {
    await resetDataset();
    showSchemaLoading("forecasts", true);
    showSchemaLoading("observations", true);
    const fileNames = await fetchFileNames();
    setStatus(`Loading ${fileNames.length} files…`);
    await loadFiles(fileNames);
    datasetUsable = true;
    setStatus(fileNames.length
      ? `Loaded ${fileNames.length} files. Run a query below.`
      : "No files match this window and selection. Previous data has been cleared.");
    loaded = fileNames.length > 0;
  } catch (error) {
    console.error("Error downloading files:", error);
    // A partially downloaded selection must not appear to be a complete dataset.
    try {
      await resetDataset();
      datasetUsable = true;
    } catch (resetError) {
      console.error("Error clearing files:", resetError);
    }
    setStatus(datasetUsable
      ? "The files could not be loaded. Choose a window and try again."
      : "The files could not be cleared. Reload this page before querying data.");
    updateSchemaStatus("forecasts", "error");
    updateSchemaStatus("observations", "error");
  } finally {
    showSchemaLoading("forecasts", false);
    showSchemaLoading("observations", false);
    setRawDataBusy(false);
  }
  if (autoRunQuery && loaded) await runQuery(null);
}

async function fetchFileNames() {
  // datetime-local values (YYYY-MM-DDTHH:MM) are UTC here; the API takes
  // RFC 3339.
  const utc = (id) => {
    const value = document.getElementById(id).value;
    return value ? `${value}:00Z` : "";
  };
  const query = new URLSearchParams({
    start: utc("start"),
    end: utc("end"),
    observations: document.getElementById("observations").checked,
    forecasts: document.getElementById("forecasts").checked,
  });
  const response = await fetch(`/files?${query}`);
  if (!response.ok) {
    throw new Error(`HTTP error! Status: ${response.status}`);
  }
  return (await response.json()).file_names;
}

async function loadFiles(fileNames) {
  // DuckDB-WASM needs absolute URLs, not relative paths.
  const apiBase = window.location.origin;
  const conn = await db.connect();
  let observation_files = [];
  let forecast_files = [];

  try {
    for (const fileName of fileNames) {
      const url = `${apiBase}/file/${fileName}`;
      if (fileName.includes("observations")) {
        observation_files.push(url);
      } else {
        forecast_files.push(url);
      }
      await db.registerFileURL(fileName, url, duckdb.DuckDBDataProtocol.HTTP, false);
    }

    for (const [table, files] of [["observations", observation_files], ["forecasts", forecast_files]]) {
      if (!files.length) {
        updateSchemaStatus(table, "empty");
        continue;
      }
      const urls = files.map((url) => "'" + url.replaceAll("'", "''") + "'").join(", ");
      await conn.query(`CREATE OR REPLACE TABLE ${table} AS
        SELECT * FROM read_parquet([${urls}], union_by_name = true, filename = true);`);
      const sample = await conn.query(`SELECT * FROM ${table} LIMIT 1;`);
      loadSchema(table, sample);
    }
  } finally {
    await conn.close();
  }
}

async function runQuery(event) {
  if (event) event.preventDefault();
  if (rawDataBusy) return;
  if (!datasetUsable) return;
  const rawQuery = document.getElementById("customQuery").value;
  clearQuerys();
  setRawDataBusy(true);
  let conn;
  try {
    conn = await db.connect();
    const queryResult = await conn.query(rawQuery);
    loadTable("queryResult", queryResult);
  } catch (error) {
    displayQueryErr(error);
  } finally {
    try {
      if (conn) await conn.close();
    } finally {
      setRawDataBusy(false);
    }
  }
}

function loadSchema(tableName, queryResult) {
  const schemaTextarea = document.getElementById(`${tableName}-schema`);
  if (!schemaTextarea) return;

  const fields = {};
  for (const field of queryResult.schema.fields) {
    fields[field.name] = { type: String(field.type), nullable: field.nullable };
  }
  schemaTextarea.value = JSON.stringify({ table_name: tableName, fields }, null, 2);
  updateSchemaStatus(tableName, "loaded", queryResult.schema.fields.length);
}

// Schema UI helper functions
function showSchemaLoading(tableName, show) {
  const loadingDiv = document.getElementById(`${tableName}-loading`);
  const schemaTextarea = document.getElementById(`${tableName}-schema`);
  if (loadingDiv) {
    if (show) {
      loadingDiv.classList.add("is-loading");
    } else {
      loadingDiv.classList.remove("is-loading");
    }
  }
  if (schemaTextarea) {
    // Hide schema while loading, show when done
    if (show) {
      schemaTextarea.classList.add("is-loading");
    } else {
      schemaTextarea.classList.remove("is-loading");
    }
  }

  // Update status while loading
  if (show) {
    updateSchemaStatus(tableName, "loading");
  }
}

function updateSchemaStatus(tableName, status, fieldCount = 0) {
  const statusTag = document.getElementById(`${tableName}-status`);
  if (!statusTag) return;

  statusTag.classList.remove(
    "is-success",
    "is-warning",
    "is-danger",
  );

  if (status === "loaded") {
    statusTag.textContent = `${fieldCount} fields`;
    statusTag.classList.add("is-success");
  } else if (status === "loading") {
    statusTag.textContent = "Loading...";
    statusTag.classList.add("is-warning");
  } else if (status === "error") {
    statusTag.textContent = "Error";
    statusTag.classList.add("is-danger");
  } else {
    statusTag.textContent = "Empty";
  }
}

// The last query's column names, types and raw values, for the CSV.
let lastResult = null;

function loadTable(tableName, queryResult) {
  deleteErr();
  deleteTable(tableName);
  const tableParentDiv = document.getElementById(`${tableName}-container`);
  if (!tableParentDiv) return;

  const fields = queryResult.schema.fields;
  const types = fields.map((field) => String(field.type));
  const columns = fields.map((_, index) => queryResult.getChildAt(index));
  const rows = [];
  for (let row = 0; row < queryResult.numRows; row++) {
    rows.push(columns.map((column) => column.get(row)));
  }
  lastResult = { names: fields.map((field) => field.name), types, rows };

  const table = document.createElement("table");
  table.classList.add("table", "is-striped", "is-narrow", "is-bordered");
  table.id = tableName;
  const headerRow = table.createTHead().insertRow();
  for (const name of lastResult.names) {
    const header = document.createElement("th");
    header.textContent = name;
    headerRow.appendChild(header);
  }
  const body = table.createTBody();
  for (const values of rows) {
    const tableRow = body.insertRow();
    values.forEach((value, index) => {
      tableRow.insertCell().textContent = cellText(value, types[index]);
    });
  }
  tableParentDiv.appendChild(table);

  // Enable download button when table is loaded
  const downloadButton = document.getElementById("downloadCsv");
  if (downloadButton) {
    downloadButton.disabled = false;
  }
}

// A value as text: nulls empty, times in ISO 8601 UTC, large integers exact.
function cellText(value, type) {
  if (value === null || value === undefined) return "";
  if (value instanceof Date) return value.toISOString();
  if (typeof value === "number" && /^(Timestamp|Date)/.test(type)) {
    return new Date(value).toISOString();
  }
  return String(value);
}

function displayQueryErr(err) {
  console.error(err);
  const parentElement = document.getElementById(`queryResult-container`);
  if (!parentElement) return;

  deleteErr();
  const errorDiv = document.createElement("div");
  errorDiv.id = "error";
  errorDiv.textContent = err;
  errorDiv.classList.add("notification", "is-danger", "is-light");
  parentElement.appendChild(errorDiv);
}

function deleteErr() {
  const parentElement = document.getElementById(`queryResult-container`);
  const childElement = document.getElementById("error");
  if (parentElement && childElement) {
    parentElement.removeChild(childElement);
  }
}

function clearQuerys(event) {
  lastResult = null;
  deleteTable("queryResult");
  deleteErr();
  // Disable download button when clearing
  const downloadButton = document.getElementById("downloadCsv");
  if (downloadButton) {
    downloadButton.disabled = true;
  }
}

function downloadCsv() {
  if (!lastResult) return;
  const { names, types, rows } = lastResult;
  const csv = [names.map((name) => escapeCsvValue(name)).join(",")];
  for (const values of rows) {
    csv.push(values.map((value, index) => csvCell(value, types[index])).join(","));
  }

  // Create and download file
  const blob = new Blob([csv.join("\n")], { type: "text/csv;charset=utf-8;" });
  const link = document.createElement("a");
  const url = URL.createObjectURL(blob);

  link.setAttribute("href", url);
  link.setAttribute(
    "download",
    `query_result_${new Date().toISOString().slice(0, 19).replace(/:/g, "-")}.csv`,
  );
  link.hidden = true;
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
  URL.revokeObjectURL(url);
}

function csvCell(value, type) {
  return typeof value === "string"
    ? escapeCsvValue(value)
    : escapeCsvValue(cellText(value, type), false);
}

// `text` marks values that were text in the result (and the column names).
function escapeCsvValue(value, text = true) {
  let str = String(value);
  // Text starting with a formula character would run as a formula when the
  // CSV is opened in a spreadsheet; prefix it so it stays text. Numbers,
  // negative ones included, are left alone.
  if (text && /^[=+\-@\t\r]/.test(str)) {
    str = "'" + str;
  }
  // Escape quotes and wrap in quotes if contains comma, quote, or newline
  if (str.includes(",") || str.includes('"') || str.includes("\n")) {
    return '"' + str.replace(/"/g, '""') + '"';
  }
  return str;
}

function deleteTable(tableName) {
  const parentElement = document.getElementById(`${tableName}-container`);
  const childElement = document.getElementById(tableName);
  if (parentElement && childElement) {
    parentElement.removeChild(childElement);
  }
}

function setupDragScroll(containerId) {
  const container = document.getElementById(containerId);
  if (!container) return;

  let isDown = false;
  let startX;
  let scrollLeft;

  container.addEventListener("mousedown", (e) => {
    // Only start drag if clicking on the container or table (not on interactive elements)
    if (
      e.target.tagName === "A" ||
      e.target.tagName === "BUTTON" ||
      e.target.tagName === "INPUT"
    ) {
      return;
    }
    isDown = true;
    container.classList.add("dragging");
    startX = e.pageX - container.offsetLeft;
    scrollLeft = container.scrollLeft;
    e.preventDefault();
  });

  container.addEventListener("mouseleave", () => {
    isDown = false;
    container.classList.remove("dragging");
  });

  container.addEventListener("mouseup", () => {
    isDown = false;
    container.classList.remove("dragging");
  });

  container.addEventListener("mousemove", (e) => {
    if (!isDown) return;
    e.preventDefault();
    const x = e.pageX - container.offsetLeft;
    const walk = (x - startX) * 1.5; // Multiply for faster scrolling
    container.scrollLeft = scrollLeft - walk;
  });
}

// Example query buttons carry their SQL in data-query (the server renders
// it from the .sql files beside this script).
document.addEventListener("click", function (event) {
  const example = event.target.closest("[data-query]");
  if (!example || !db || rawDataBusy || !datasetUsable) return;
  const textarea = document.getElementById("customQuery");
  if (textarea) textarea.value = example.dataset.query;
  runQuery(null);
});

// The page always loads as a whole document (see raw_data.rs).
document.addEventListener("DOMContentLoaded", initRawDataPage);
